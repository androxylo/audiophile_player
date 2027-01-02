# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 androxylo
#
# Builds an unsigned Microsoft Store / sideload MSIX package for Audiophile Player (x64).
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts\build-msix.ps1
#   powershell -ExecutionPolicy Bypass -File scripts\build-msix.ps1 -Version 0.7.4 -AppZip dist\audiophile-player-v0.7.4-win-x64.zip -OutDir dist-msix
#
# NOTE: Never attach the unsigned .msix to a public GitHub Release; upload it to Microsoft
# Partner Center (the Store re-signs it) or self-sign locally for sideload testing only.

param(
    [string]$Version = '',
    [string]$AppZip = '',
    [string]$OutDir = 'dist-msix',
    [switch]$AllowPrerelease
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot

if (-not $Version) {
    $cargoToml = Get-Content -LiteralPath (Join-Path $repoRoot 'Cargo.toml') -Raw
    if ($cargoToml -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
        throw 'Could not read [workspace.package] version from Cargo.toml'
    }
    $Version = $Matches[1]
}
$Version = $Version.Trim().TrimStart('v')
if ($Version -match '-') {
    if (-not $AllowPrerelease) {
        throw "Refusing to build Microsoft Store MSIX for prerelease version '$Version' (Store requires X.Y.Z.0)."
    }
    $Version = ($Version -split '-')[0]
}
if ($Version -notmatch '^\d+\.\d+\.\d+$') {
    throw "Invalid version '$Version'; expected X.Y.Z."
}
$version4 = "$Version.0"

$makeappx = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\makeappx.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1
if (-not $makeappx) {
    throw 'makeappx.exe not found under Windows Kits\10\bin\*\x64\ (install the Windows 10/11 SDK).'
}

$tmpRoot = Join-Path ([IO.Path]::GetTempPath()) ('ap-msix-' + [Guid]::NewGuid().ToString('N'))
$stage = Join-Path $tmpRoot 'stage'
New-Item -ItemType Directory -Force -Path $stage | Out-Null

try {
    if ($AppZip) {
        $zipFull = (Resolve-Path -LiteralPath $AppZip).Path
        $extract = Join-Path $tmpRoot 'extract'
        Expand-Archive -LiteralPath $zipFull -DestinationPath $extract -Force
        $srcRoot = $extract
        if (-not (Test-Path -LiteralPath (Join-Path $srcRoot 'audiophile-player.exe'))) {
            $inner = Get-ChildItem -LiteralPath $extract -Directory | Select-Object -First 1
            if ($inner -and (Test-Path -LiteralPath (Join-Path $inner.FullName 'audiophile-player.exe'))) {
                $srcRoot = $inner.FullName
            } else {
                throw "audiophile-player.exe not found in $zipFull"
            }
        }
        Copy-Item -Recurse -Force -Path (Join-Path $srcRoot '*') -Destination $stage
    } else {
        $exe = Join-Path $repoRoot 'target\release\audiophile-player.exe'
        if (-not (Test-Path -LiteralPath $exe)) {
            throw "Release binary not found at $exe (run 'cargo build --release --locked --bin audiophile-player' first or pass -AppZip)."
        }
        Copy-Item -Force -LiteralPath $exe -Destination (Join-Path $stage 'audiophile-player.exe')
        foreach ($f in @('README.md', 'LICENSE', 'PRIVACY.md')) {
            $p = Join-Path $repoRoot $f
            if (Test-Path -LiteralPath $p) { Copy-Item -Force -LiteralPath $p -Destination (Join-Path $stage $f) }
        }
        $docsSrc = Join-Path $repoRoot 'docs'
        if (Test-Path -LiteralPath $docsSrc) {
            $docsDst = Join-Path $stage 'docs'
            New-Item -ItemType Directory -Force -Path $docsDst | Out-Null
            Get-ChildItem -LiteralPath $docsSrc -File -Filter '*.md' | ForEach-Object {
                Copy-Item -Force -LiteralPath $_.FullName -Destination (Join-Path $docsDst $_.Name)
            }
        }
    }

    # Ensure PRIVACY.md is included even when staging from an older app zip.
    $privacySrc = Join-Path $repoRoot 'PRIVACY.md'
    $privacyDst = Join-Path $stage 'PRIVACY.md'
    if ((Test-Path -LiteralPath $privacySrc) -and -not (Test-Path -LiteralPath $privacyDst)) {
        Copy-Item -Force -LiteralPath $privacySrc -Destination $privacyDst
    }

    # Strip scripts\, docs\design\, and lowercase assets\ so packaging\msix\Assets creates exact-case Assets\ for makeappx/Partner Center.
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue (Join-Path $stage 'scripts')
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue (Join-Path $stage 'docs\design')
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue (Join-Path $stage 'assets')

    # Hard hygiene gate (Store forbids drivers, PowerShell scripts, and portable config beside exe).
    $forbidden = @(Get-ChildItem -Recurse -File -LiteralPath $stage | Where-Object {
        $_.Extension.ToLowerInvariant() -in @('.sys', '.inf', '.cat', '.ps1', '.pdb', '.pfx', '.pvk', '.key') -or
        $_.Name -ieq 'audiophile-player.toml'
    })
    if ($forbidden.Count -gt 0) {
        $list = ($forbidden | ForEach-Object { $_.FullName }) -join ', '
        throw "Forbidden file(s) found in MSIX stage: $list"
    }

    Copy-Item -Recurse -Force -Path (Join-Path $repoRoot 'packaging\msix\Assets') -Destination (Join-Path $stage 'Assets')
    $manifestTpl = Get-Content -LiteralPath (Join-Path $repoRoot 'packaging\msix\AppxManifest.xml') -Raw
    $manifestRendered = $manifestTpl.Replace('__VERSION4__', $version4)
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText((Join-Path $stage 'AppxManifest.xml'), $manifestRendered, $utf8NoBom)

    if (-not [IO.Path]::IsPathRooted($OutDir)) {
        $OutDir = Join-Path $repoRoot $OutDir
    }
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $outMsix = Join-Path $OutDir "audiophile-player-v$Version-win-x64.msix"

    Write-Host "==> Packing $outMsix with $($makeappx.FullName) (Version=$version4)"
    & $makeappx.FullName pack /d $stage /p $outMsix /o
    if ($LASTEXITCODE -ne 0) {
        throw "makeappx pack failed with exit code $LASTEXITCODE"
    }

    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $outMsix).Hash.ToLowerInvariant()
    $size = (Get-Item -LiteralPath $outMsix).Length
    Write-Host "  [ok] $outMsix ($size bytes)"
    Write-Host "  [ok] SHA-256: $hash"
} finally {
    Remove-Item -Recurse -Force -LiteralPath $tmpRoot -ErrorAction SilentlyContinue
}

# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 androxylo
#
# Audiophile Player Windows Bootstrap Installer
# Installs a SHA-256 verified prebuilt release zip by default (pass -Source to build from source).
# Safe under both `-File` and `irm ... | iex` (never calls bare `exit` under iex).
# Exit codes: 0=ok, 10=prereqs/disk/args, 20=git, 30=build, 40=binary-verify, 50=post-check

param(
    [string]$Dir = (Join-Path $env:LOCALAPPDATA 'AudiophilePlayer'),
    [string]$Ref = '',
    [switch]$Source,
    [switch]$Binary,
    [switch]$Firewall,
    [switch]$RequireSignature,
    [switch]$SkipAttestation,
    [switch]$RequireAttestation,
    [switch]$NonInteractive,
    [switch]$WhatIf,
    [switch]$SkipShortcuts,
    [switch]$RegisterMcp,
    [switch]$Uninstall,
    [switch]$Prune
)

$script:RepoUrl = 'https://github.com/androxylo/audiophile_player.git'
$script:RepoSlug = 'androxylo/audiophile_player'
$script:MinisignPubkeys = @(
    'U0yWMnE4SjzOYoNnb5Iii84ZYMlUwtAdSyiNmZ4sIO+hpJjqgYIJ6b3X',
    'U0y/xYGt2Mjh1R1Kod8VvcJacSLtm5fCpQUdqAx8V7wEBbqStU3Y/1g+'
)

function Write-Step([string]$Msg) { Write-Host "==> $Msg" -ForegroundColor Cyan }
function Write-Ok([string]$Msg)   { Write-Host "  [ok] $Msg" -ForegroundColor Green }
function Write-Warn([string]$Msg) { Write-Host "  [warn] $Msg" -ForegroundColor Yellow }
function Fail([string]$Msg, [int]$Code) {
    $e = New-Object System.Exception $Msg
    $e.Data['ExitCode'] = $Code
    throw $e
}

function Refresh-ProcessPath {
    $machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    $parts = @($cargoBin, $userPath, $machinePath) | Where-Object { $_ }
    $env:PATH = ($parts -join ';')
}

function Test-ToolchainLinker {
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        if (Get-Command rustup -ErrorAction SilentlyContinue) {
            $active = (& rustup show active-toolchain 2>$null | Out-String)
            if ($LASTEXITCODE -eq 0 -and $active -match '-gnu\b') {
                return $true
            }
        }
        $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
        if (Test-Path -LiteralPath $vswhere) {
            $found = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
            if ($LASTEXITCODE -eq 0 -and $found) { return $true }
        }
    } finally {
        $ErrorActionPreference = $prevEap
    }
    return [bool](Get-Command link.exe -ErrorAction SilentlyContinue)
}

function Get-MinisignMajor {
    $cmd = Get-Command minisign -ErrorAction SilentlyContinue
    if (-not $cmd) { return -1 }
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $out = (& $cmd.Source -v 2>&1 | Out-String)
        if ($out -match '(\d+)\.(\d+)') { return [int]$Matches[1] }
        return 0
    } catch {
        return 0
    } finally {
        $ErrorActionPreference = $prevEap
    }
}

function Get-BaseVersion([string]$Ver) {
    $clean = (($Ver -replace '^v', '') -split '-')[0]
    try { return [version]$clean } catch { return [version]'0.0.0' }
}

function Get-InstalledVersion([string]$ExePath) {
    if (-not (Test-Path -LiteralPath $ExePath)) { return [version]'0.0.0' }
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $out = (& $ExePath --version 2>$null | Out-String)
        if ($out -match 'v?(\d+\.\d+\.\d+)') { return [version]$Matches[1] }
    } catch {} finally {
        $ErrorActionPreference = $prevEap
    }
    return [version]'0.0.0'
}

function Stop-RunningPlayer([string]$Root) {
    $installedExe = Join-Path $Root 'audiophile-player.exe'
    $running = @(Get-Process -Name 'audiophile-player' -ErrorAction SilentlyContinue)
    if ($running.Count -eq 0) { return }
    Write-Step 'Stopping running audiophile-player.exe before updating binary'
    if (Test-Path -LiteralPath $installedExe) {
        try { & $installedExe stop --when now 2>$null | Out-Null } catch {}
        Start-Sleep -Milliseconds 500
    }
    $still = @(Get-Process -Name 'audiophile-player' -ErrorAction SilentlyContinue)
    if ($still.Count -gt 0) {
        Write-Warn 'Graceful stop did not exit; terminating remaining audiophile-player process.'
        $still | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 300
    }
}

function Write-InstallReceipt([string]$Root, [hashtable]$Data) {
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add('# Managed by audiophile-player bootstrap.ps1')
    foreach ($k in ($Data.Keys | Sort-Object)) {
        $v = [string]$Data[$k]
        $v = $v.Replace("'", "''")
        $lines.Add("${k}: '${v}'")
    }
    Set-Content -LiteralPath (Join-Path $Root 'install-receipt.yaml') -Value ($lines -join "`r`n") -Encoding ASCII
}

function Resolve-ReleaseMetadata([string]$RepoSlug, [string]$Ref) {
    $isLatest = ($Ref -in @('latest', 'main', ''))
    $apiUrl = if ($isLatest) {
        "https://api.github.com/repos/$RepoSlug/releases/latest"
    } else {
        "https://api.github.com/repos/$RepoSlug/releases/tags/$Ref"
    }
    Write-Step "Fetching release metadata from $apiUrl"
    try {
        $rel = Invoke-RestMethod -Uri $apiUrl -Headers @{ 'User-Agent' = 'audiophile-player-bootstrap' }
        $zipAsset = $rel.assets | Where-Object { $_.name -match '^audiophile-player-v[0-9].*-win-x64\.zip$' } | Select-Object -First 1
        $shaAsset = $rel.assets | Where-Object { $_.name -eq 'SHA256SUMS' -or ($zipAsset -and $_.name -eq ($zipAsset.name + '.sha256')) } | Select-Object -First 1
        $sigAsset = $rel.assets | Where-Object { $_.name -eq 'SHA256SUMS.minisig' } | Select-Object -First 1
        if (-not $zipAsset -or -not $shaAsset) {
            Fail 'Release is missing win-x64 zip or SHA-256 checksum asset. Run with -Source to build from source instead.' 40
        }
        return @{
            tag_name     = [string]$rel.tag_name
            zip_name     = [string]$zipAsset.name
            zip_url      = [string]$zipAsset.browser_download_url
            sha_name     = [string]$shaAsset.name
            sha_url      = [string]$shaAsset.browser_download_url
            minisig_url  = if ($sigAsset) { [string]$sigAsset.browser_download_url } else { '' }
        }
    } catch {
        if ($_.Exception.Data -and $_.Exception.Data.Contains('ExitCode')) { throw }
        if (-not $isLatest) {
            Fail "No published GitHub Release found at $apiUrl. Run with -Source to build from source instead." 40
        }
        # Fallback when unauthenticated api.github.com rate-limits (60 req/hr per NAT IP)
        Write-Warn "GitHub API unavailable ($($_.Exception.Message)); falling back to direct latest/download/SHA256SUMS."
        $sumsUrl = "https://github.com/$RepoSlug/releases/latest/download/SHA256SUMS"
        try {
            $resp = Invoke-WebRequest -UseBasicParsing -Uri $sumsUrl
            $sumsText = if ($resp.Content -is [byte[]]) { [System.Text.Encoding]::UTF8.GetString($resp.Content) } else { [string]$resp.Content }
        } catch {
            Fail "No published GitHub Release found at $apiUrl or $sumsUrl. Run with -Source to build from source instead." 40
        }
        if ($sumsText -notmatch '(audiophile-player-v(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)-win-x64\.zip)') {
            Fail 'Direct SHA256SUMS fallback did not list a versioned win-x64 release zip. Run with -Source to build from source instead.' 40
        }
        $zipName = $Matches[1]
        $tagName = "v$($Matches[2])"
        $dlBase = "https://github.com/$RepoSlug/releases/download/$tagName"
        return @{
            tag_name    = $tagName
            zip_name    = $zipName
            zip_url     = "$dlBase/$zipName"
            sha_name    = 'SHA256SUMS'
            sha_url     = "$dlBase/SHA256SUMS"
            minisig_url = "$dlBase/SHA256SUMS.minisig"
        }
    }
}

function Verify-BinaryDownloads {
    param(
        [string]$ZipFile,
        [string]$ZipName,
        [string]$ShaFile,
        [string]$ShaName,
        [string]$MinisigUrl,
        [string]$TmpDir,
        [bool]$RequireSignature,
        [bool]$SkipAttestation,
        [bool]$RequireAttestation,
        [string]$RepoSlug
    )
    $actualHash = (Get-FileHash -Algorithm SHA256 -Path $ZipFile).Hash.ToLowerInvariant()
    $shaText = Get-Content -LiteralPath $ShaFile -Raw
    $matchedLine = ($shaText -split "`r?`n") | Where-Object { $_ -match ('(?:\s|\*)' + [regex]::Escape($ZipName) + '\s*$') } | Select-Object -First 1
    if (-not $matchedLine -or ($matchedLine.Trim().Split()[0].ToLowerInvariant() -ne $actualHash)) {
        Fail "SHA-256 verification FAILED for $ZipName!" 40
    }
    Write-Ok "SHA-256 verified: $actualHash"

    # Minisign 2.x verification (SLH-DSA): older 0.x/1.x builds cannot verify SLH-DSA signatures.
    $msMajor = Get-MinisignMajor
    if ($MinisigUrl -and $ShaName -eq 'SHA256SUMS' -and $msMajor -ge 2) {
        $sigFile = Join-Path $TmpDir 'SHA256SUMS.minisig'
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $MinisigUrl -OutFile $sigFile
        } catch {
            if ($RequireSignature) {
                Fail "Failed to download SHA256SUMS.minisig (-RequireSignature): $($_.Exception.Message)" 40
            }
            Write-Warn 'SHA256SUMS.minisig could not be downloaded; skipping Minisign check.'
            $sigFile = ''
        }
        if ($sigFile -and (Test-Path -LiteralPath $sigFile)) {
            $sigOk = $false
            $prevEap = $ErrorActionPreference
            $ErrorActionPreference = 'Continue'
            try {
                foreach ($pk in $script:MinisignPubkeys) {
                    & minisign -V -P $pk -m $ShaFile -x $sigFile 2>$null | Out-Null
                    if ($LASTEXITCODE -eq 0) { $sigOk = $true; break }
                }
            } finally {
                $ErrorActionPreference = $prevEap
            }
            if (-not $sigOk) {
                Fail 'Minisign signature verification FAILED for SHA256SUMS!' 40
            }
            Write-Ok 'Minisign 2.x signature verified for SHA256SUMS.'
        }
    } elseif ($RequireSignature) {
        Fail 'Minisign >= 2.0 and SHA256SUMS.minisig are required (-RequireSignature).' 40
    } elseif ($msMajor -ge 0 -and $msMajor -lt 2) {
        Write-Warn 'minisign on PATH is older than 2.0 (no SLH-DSA support); skipping signature check.'
    }

    if (-not $SkipAttestation) {
        $hasGh = [bool](Get-Command gh -ErrorAction SilentlyContinue)
        $ghAuthed = $false
        if ($hasGh) {
            $ghAuthed = [bool]($env:GH_TOKEN -or $env:GITHUB_TOKEN)
            if (-not $ghAuthed) {
                $prevEap = $ErrorActionPreference
                $ErrorActionPreference = 'Continue'
                try {
                    & gh auth status 2>$null | Out-Null
                    $ghAuthed = ($LASTEXITCODE -eq 0)
                } finally {
                    $ErrorActionPreference = $prevEap
                }
            }
        }
        if (-not $hasGh -or -not $ghAuthed) {
            if ($RequireAttestation) {
                Fail "GitHub CLI ('gh') is missing or not authenticated and -RequireAttestation was set. Install 'gh' and run 'gh auth login', omit -RequireAttestation to rely on SHA-256 over TLS, or pass -Source to build from source." 40
            }
            Write-Warn 'SHA-256 verified against SHA256SUMS over TLS. Skipping GitHub provenance attestation because gh CLI is not installed or authenticated (pass -RequireAttestation to enforce it).'
        } else {
            & gh attestation verify $ZipFile --repo $RepoSlug | Out-Host
            if ($LASTEXITCODE -ne 0) {
                Fail 'GitHub build provenance attestation verification FAILED.' 40
            }
            Write-Ok 'GitHub build provenance attestation verified.'
        }
    } else {
        Write-Warn 'Skipping GitHub build provenance attestation (-SkipAttestation explicitly set; SHA-256 verified).'
    }

    return $actualHash
}

function Invoke-ApBootstrap {
    param(
        [string]$Dir = (Join-Path $env:LOCALAPPDATA 'AudiophilePlayer'),
        [string]$Ref = '',
        [bool]$Source = $false,
        [bool]$Binary = $false,
        [bool]$Firewall = $false,
        [bool]$RequireSignature = $false,
        [bool]$SkipAttestation = $false,
        [bool]$RequireAttestation = $false,
        [bool]$NonInteractive = $false,
        [bool]$WhatIf = $false,
        [bool]$SkipShortcuts = $false,
        [bool]$RegisterMcp = $false,
        [bool]$Uninstall = $false,
        [bool]$Prune = $false
    )

    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    if ($Source -and $Binary) {
        Fail '-Source and -Binary are mutually exclusive.' 10
    }
    if ($Binary) {
        Write-Warn '-Binary is now the default and can be omitted.'
    }
    $UseSource = [bool]$Source
    if (-not $Ref) {
        $Ref = if ($UseSource) { 'main' } else { 'latest' }
    }

    if ($Uninstall) {
        Write-Step "Uninstalling Audiophile Player from $Dir (music library and %APPDATA%\audiophile-player\config.toml are preserved)"
        if ($WhatIf) {
            Write-Host "  [WhatIf] Would stop audiophile-player, remove Start Menu/Desktop shortcuts (and firewall rule if registered), and remove $Dir"
            return 0
        }
        $installedExe = Join-Path $Dir 'audiophile-player.exe'
        if (Test-Path -LiteralPath $installedExe) {
            try { & $installedExe stop --when now 2>$null | Out-Null } catch {}
        }
        $still = @(Get-Process -Name 'audiophile-player' -ErrorAction SilentlyContinue)
        if ($still.Count -gt 0) {
            Write-Warn 'Graceful stop did not exit; terminating remaining audiophile-player process.'
            $still | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 300
        }
        if (Test-Path -LiteralPath $installedExe) {
            $curVer = Get-InstalledVersion $installedExe
            if ($curVer -ge [version]'0.7.2') {
                Write-Step 'Running audiophile-player uninstall --keep-exe --yes'
                $prevEap = $ErrorActionPreference
                $ErrorActionPreference = 'Continue'
                try { & $installedExe uninstall --keep-exe --yes | Out-Host } catch {} finally { $ErrorActionPreference = $prevEap }
            }
        }
        foreach ($lnk in @(
            (Join-Path ([Environment]::GetFolderPath('Desktop')) 'Audiophile Player.lnk'),
            (Join-Path ([Environment]::GetFolderPath('Programs')) 'Audiophile Player.lnk')
        )) {
            if (Test-Path -LiteralPath $lnk) { Remove-Item -Force -LiteralPath $lnk }
        }
        if (Test-Path -LiteralPath $Dir) { Remove-Item -Recurse -Force -LiteralPath $Dir }
        Write-Ok 'Uninstall complete.'
        return 0
    }

    if ($Prune) {
        $binRoot = Join-Path $Dir 'bin'
        Write-Step "Pruning old versions under $binRoot (keeping newest 2)"
        if (Test-Path -LiteralPath $binRoot) {
            $versions = @(Get-ChildItem -LiteralPath $binRoot -Directory | Sort-Object LastWriteTimeUtc -Descending)
            $toDrop = $versions | Select-Object -Skip 2
            foreach ($d in $toDrop) {
                if ($WhatIf) { Write-Host "  [WhatIf] Would remove $($d.FullName)" }
                else { Remove-Item -Recurse -Force -LiteralPath $d.FullName; Write-Ok "Removed $($d.Name)" }
            }
        }
        return 0
    }

    # Step 0: OS and disk space check
    if (-not [Environment]::Is64BitOperatingSystem) {
        Fail 'Audiophile Player requires 64-bit Windows 10/11.' 10
    }
    $driveRoot = Split-Path -Qualifier $Dir
    if (-not $driveRoot) { $driveRoot = $env:SystemDrive }
    $driveLetter = $driveRoot.TrimEnd(':')
    $minGb = if ($UseSource) { 5.0 } else { 0.5 }
    $psDrive = Get-PSDrive -Name $driveLetter -ErrorAction SilentlyContinue
    if ($psDrive -and ($psDrive.Free / 1GB) -lt $minGb) {
        Fail ("Insufficient free disk space on {0}: need at least {1:N1} GB." -f $driveRoot, $minGb) 10
    }

    $activeExe = ''
    $installVer = '0.0.0'
    $commitSha = ''
    $zipSha = ''

    if ($UseSource) {
        # Opt-in source-build path (-Source)
        Write-Step 'Checking Windows source-build prerequisites (Git, Rustup, Visual Studio C++ Build Tools)'
        Refresh-ProcessPath
        $hasGit = [bool](Get-Command git -ErrorAction SilentlyContinue)
        $hasCargo = [bool](Get-Command cargo -ErrorAction SilentlyContinue)
        $hasLinker = Test-ToolchainLinker

        if (-not ($hasGit -and $hasCargo -and $hasLinker)) {
            $winget = Get-Command winget -ErrorAction SilentlyContinue
            if (-not $winget) {
                Fail 'WinGet is required to install missing build tools. Install App Installer from Microsoft Store or install Git, Rustup, and VS 2022 Build Tools manually.' 10
            }
            $missing = @()
            if (-not $hasGit)    { $missing += 'Git.Git' }
            if (-not $hasCargo)  { $missing += 'Rustlang.Rustup' }
            if (-not $hasLinker) { $missing += 'Microsoft.VisualStudio.2022.BuildTools' }
            Write-Warn "Missing build tools: $($missing -join ', ')"
            if ($WhatIf) {
                Write-Host "  [WhatIf] Would install via WinGet: $($missing -join ', ')"
            } else {
                Write-Warn "Windows may display a User Account Control (UAC) elevation prompt to install: $($missing -join ', ')."
                Write-Warn 'If installation pauses, check the taskbar for a blinking UAC shield and click Yes.'
                foreach ($pkg in $missing) {
                    $wgArgs = @('install', '--exact', '--id', $pkg, '--source', 'winget', '--accept-package-agreements', '--accept-source-agreements')
                    if ($NonInteractive) {
                        $wgArgs += @('--silent', '--disable-interactivity')
                    }
                    if ($pkg -eq 'Microsoft.VisualStudio.2022.BuildTools') {
                        $wgArgs += @('--override', '--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended')
                    }
                    & winget @wgArgs | Out-Host
                    if ($LASTEXITCODE -ne 0) {
                        Fail "WinGet install failed for $pkg (exit $LASTEXITCODE)." 10
                    }
                }
                Refresh-ProcessPath
            }
        } else {
            Write-Ok 'Git, Cargo, and MSVC C++ Build Tools are present.'
        }

        $srcDir = Join-Path $Dir 'src'
        Write-Step "Fetching source ($($script:RepoUrl) @ $Ref) into $srcDir"
        if ($WhatIf) {
            Write-Host "  [WhatIf] Would clone/update $($script:RepoUrl) ($Ref) into $srcDir and run cargo build --release --bin audiophile-player"
            return 0
        }
        New-Item -ItemType Directory -Force -Path $Dir | Out-Null
        if (-not (Test-Path -LiteralPath (Join-Path $srcDir '.git'))) {
            & git clone --branch $Ref --depth 1 $script:RepoUrl $srcDir | Out-Host
            if ($LASTEXITCODE -ne 0) { Fail "git clone failed (exit $LASTEXITCODE)." 20 }
        } else {
            Push-Location $srcDir
            try {
                & git fetch --depth 1 origin $Ref | Out-Host
                if ($LASTEXITCODE -ne 0) { Fail "git fetch failed (exit $LASTEXITCODE)." 20 }
                & git checkout FETCH_HEAD | Out-Host
                if ($LASTEXITCODE -ne 0) { Fail "git checkout failed (exit $LASTEXITCODE)." 20 }
            } finally { Pop-Location }
        }

        Push-Location $srcDir
        try {
            $commitSha = (& git rev-parse --short=12 HEAD | Out-String).Trim()
            Write-Step 'Building audiophile-player.exe (release, --locked)'
            & cargo build --release --locked --bin audiophile-player | Out-Host
            if ($LASTEXITCODE -ne 0) { Fail "cargo build failed (exit $LASTEXITCODE)." 30 }
            $cargoToml = Get-Content -LiteralPath (Join-Path $srcDir 'Cargo.toml') -Raw
            if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') { $installVer = $Matches[1] }
        } finally { Pop-Location }

        Stop-RunningPlayer $Dir
        $verDir = Join-Path $Dir "bin\v$installVer"
        New-Item -ItemType Directory -Force -Path $verDir, (Join-Path $Dir 'scripts'), (Join-Path $Dir 'assets'), (Join-Path $Dir 'docs') | Out-Null
        $activeExe = Join-Path $verDir 'audiophile-player.exe'
        Copy-Item -Force (Join-Path $srcDir 'target\release\audiophile-player.exe') $activeExe
        Copy-Item -Force $activeExe (Join-Path $Dir 'audiophile-player.exe')
        Copy-Item -Force (Join-Path $srcDir 'audiophile-player.example.toml') $Dir
        Copy-Item -Force (Join-Path $srcDir 'assets\audiophile-player.ico') (Join-Path $Dir 'assets\')
        foreach ($sc in @('launch-audiophile-player.ps1', 'install-shortcuts.ps1')) {
            if (Test-Path -LiteralPath (Join-Path $srcDir "scripts\$sc")) {
                Copy-Item -Force (Join-Path $srcDir "scripts\$sc") (Join-Path $Dir 'scripts\')
            }
        }
        foreach ($doc in @('QUICK_START.md', 'GETTING_STARTED.md', 'SOUND_ENGINE.md', 'ULTIMATE_MODE.md', 'CLI.md', 'FILTER_PREFERENCES.md', 'WHATS_NEW.md')) {
            if (Test-Path -LiteralPath (Join-Path $srcDir "docs\$doc")) {
                Copy-Item -Force (Join-Path $srcDir "docs\$doc") (Join-Path $Dir 'docs\')
            }
        }
        Write-InstallReceipt $Dir @{
            install_kind = 'source'
            version      = $installVer
            ref          = $Ref
            commit       = $commitSha
            exe_path     = $activeExe
            installed_at = (Get-Date).ToUniversalTime().ToString('o')
        }
    } else {
        # Default verified prebuilt binary path
        $isLatest = ($Ref -in @('latest', 'main'))
        $apiDesc = if ($isLatest) {
            "https://api.github.com/repos/$($script:RepoSlug)/releases/latest"
        } else {
            "https://api.github.com/repos/$($script:RepoSlug)/releases/tags/$Ref"
        }
        if ($WhatIf) {
            Write-Step "Fetching release metadata from $apiDesc"
            Write-Host "  [WhatIf] Would download release zip + SHA256SUMS from $apiDesc, verify SHA-256 (plus Minisign 2.x / gh attestation if installed), extract to $Dir, and run setup"
            return 0
        }
        $meta = Resolve-ReleaseMetadata -RepoSlug $script:RepoSlug -Ref $Ref
        $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("ap-bootstrap-" + [Guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
        try {
            $zipFile = Join-Path $tmpDir $meta.zip_name
            $shaFile = Join-Path $tmpDir $meta.sha_name
            Invoke-WebRequest -UseBasicParsing -Uri $meta.zip_url -OutFile $zipFile
            Invoke-WebRequest -UseBasicParsing -Uri $meta.sha_url -OutFile $shaFile

            $zipSha = Verify-BinaryDownloads `
                -ZipFile $zipFile `
                -ZipName $meta.zip_name `
                -ShaFile $shaFile `
                -ShaName $meta.sha_name `
                -MinisigUrl $meta.minisig_url `
                -TmpDir $tmpDir `
                -RequireSignature $RequireSignature `
                -SkipAttestation $SkipAttestation `
                -RequireAttestation $RequireAttestation `
                -RepoSlug $script:RepoSlug

            Stop-RunningPlayer $Dir
            $installVer = ($meta.tag_name -replace '^v', '')
            $verDir = Join-Path $Dir "bin\v$installVer"
            if (Test-Path -LiteralPath $verDir) { Remove-Item -Recurse -Force -LiteralPath $verDir }
            New-Item -ItemType Directory -Force -Path $verDir | Out-Null
            Expand-Archive -Path $zipFile -DestinationPath (Join-Path $tmpDir 'extract') -Force
            $inner = Get-ChildItem -LiteralPath (Join-Path $tmpDir 'extract') -Directory | Select-Object -First 1
            $copyRoot = if ($inner) { $inner.FullName } else { (Join-Path $tmpDir 'extract') }
            Copy-Item -Recurse -Force "$copyRoot\*" $verDir
            Copy-Item -Recurse -Force "$copyRoot\*" $Dir
            $activeExe = Join-Path $verDir 'audiophile-player.exe'
            Write-InstallReceipt $Dir @{
                install_kind = 'binary'
                version      = $installVer
                ref          = $meta.tag_name
                sha256       = $zipSha
                exe_path     = $activeExe
                installed_at = (Get-Date).ToUniversalTime().ToString('o')
            }
        } finally {
            if (Test-Path -LiteralPath $tmpDir) { Remove-Item -Recurse -Force -LiteralPath $tmpDir }
        }
    }

    $stableExe = Join-Path $Dir 'audiophile-player.exe'
    $baseVer = Get-BaseVersion $installVer
    if ($baseVer -ge [version]'0.7.2') {
        $sArgs = @(
            'setup',
            ('--shortcut=' + $(if ($SkipShortcuts) { 'no' } else { 'yes' })),
            ('--firewall=' + $(if ($Firewall) { 'yes' } else { 'no' })),
            '--yes'
        )
        Write-Step "Running audiophile-player $($sArgs -join ' ')"
        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        try {
            & $stableExe @sArgs | Out-Host
            $setupCode = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $prevEap
        }
        if ($setupCode -eq 6) {
            Write-Warn 'UAC declined: no firewall rule. Phone UPnP apps need: audiophile-player setup --firewall=yes'
        } elseif ($setupCode -ne 0) {
            Write-Warn "setup exited with $setupCode (install itself succeeded)"
        }
    } elseif (-not $SkipShortcuts) {
        $shortcutScript = Join-Path $Dir 'scripts\install-shortcuts.ps1'
        if (Test-Path -LiteralPath $shortcutScript) {
            Write-Step 'Installing Start Menu and Desktop shortcuts'
            & powershell -ExecutionPolicy Bypass -File $shortcutScript | Out-Host
        }
    }

    if ($RegisterMcp) {
        $mcpSnippet = Join-Path $Dir 'mcp-config.json'
        $escapedExe = $stableExe.Replace('\', '\\')
        $json = "{`r`n  `"mcpServers`": {`r`n    `"audiophile-player`": {`r`n      `"command`": `"$escapedExe`",`r`n      `"args`": [`"mcp`"]`r`n    }`r`n  }`r`n}"
        Set-Content -LiteralPath $mcpSnippet -Value $json -Encoding ASCII
        Write-Ok "Wrote MCP server snippet to $mcpSnippet (merge into your AI client MCP config)."
    }

    Write-Step 'Running post-install verification (audiophile-player doctor)'
    if (-not (Test-Path -LiteralPath $activeExe)) {
        Fail "Installed binary missing: $activeExe" 50
    }
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $activeExe --version | Out-Host
        if ($LASTEXITCODE -ne 0) { Fail "Installed binary failed --version (exit $LASTEXITCODE)." 50 }
        & $activeExe doctor | Out-Host
    } finally {
        $ErrorActionPreference = $prevEap
    }
    Write-Ok "Audiophile Player v$installVer installed in $Dir"
    if (-not $Firewall) {
        Write-Host "  [tip] UPnP renderer for phone apps: run `"$stableExe`" setup --firewall=yes (one UAC prompt)" -ForegroundColor Gray
    }
    return 0
}

if ($MyInvocation.InvocationName -ne '.') {
    $apCode = 0
    try {
        $apCode = [int](Invoke-ApBootstrap `
            -Dir $Dir `
            -Ref $Ref `
            -Source ([bool]$Source) `
            -Binary ([bool]$Binary) `
            -Firewall ([bool]$Firewall) `
            -RequireSignature ([bool]$RequireSignature) `
            -SkipAttestation ([bool]$SkipAttestation) `
            -RequireAttestation ([bool]$RequireAttestation) `
            -NonInteractive ([bool]$NonInteractive) `
            -WhatIf ([bool]$WhatIf) `
            -SkipShortcuts ([bool]$SkipShortcuts) `
            -RegisterMcp ([bool]$RegisterMcp) `
            -Uninstall ([bool]$Uninstall) `
            -Prune ([bool]$Prune) | Select-Object -Last 1)
    } catch {
        Write-Host "error: $($_.Exception.Message)" -ForegroundColor Red
        $apCode = if ($_.Exception.Data -and $_.Exception.Data.Contains('ExitCode')) {
            [int]$_.Exception.Data['ExitCode']
        } else {
            1
        }
    }
    if ($PSCommandPath) { exit $apCode }
    $global:LASTEXITCODE = $apCode
}

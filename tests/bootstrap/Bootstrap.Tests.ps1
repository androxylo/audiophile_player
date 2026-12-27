# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 androxylo

BeforeAll {
    $script:BootstrapPath = (Resolve-Path (Join-Path $PSScriptRoot '..\..\scripts\bootstrap.ps1')).Path
    . $script:BootstrapPath
}

Describe 'bootstrap.ps1 verification and fallback security gates' {
    BeforeEach {
        $script:Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ('ap-pester-' + [Guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Force -Path $script:Tmp | Out-Null
        $script:ZipName = 'audiophile-player-v0.7.3-win-x64.zip'
        $script:ZipFile = Join-Path $script:Tmp $script:ZipName
        [System.IO.File]::WriteAllText($script:ZipFile, 'synthetic-zip-payload')
        $script:RealHash = (Get-FileHash -Algorithm SHA256 -Path $script:ZipFile).Hash.ToLowerInvariant()
        $script:ShaFile = Join-Path $script:Tmp 'SHA256SUMS'
    }

    AfterEach {
        if ($script:Tmp -and (Test-Path -LiteralPath $script:Tmp)) {
            Remove-Item -Recurse -Force -LiteralPath $script:Tmp
        }
    }

    It 'fails closed with exit code 40 on SHA-256 mismatch' {
        $badHash = '0' * 64
        Set-Content -LiteralPath $script:ShaFile -Value "$badHash  $($script:ZipName)" -Encoding ASCII

        $caught = $null
        try {
            Verify-BinaryDownloads `
                -ZipFile $script:ZipFile `
                -ZipName $script:ZipName `
                -ShaFile $script:ShaFile `
                -ShaName 'SHA256SUMS' `
                -MinisigUrl '' `
                -TmpDir $script:Tmp `
                -RequireSignature $false `
                -SkipAttestation $true `
                -RequireAttestation $false `
                -RepoSlug 'androxylo/audiophile_player'
        } catch {
            $caught = $_
        }

        $caught | Should -Not -BeNullOrEmpty
        $caught.Exception.Data['ExitCode'] | Should -Be 40
        $caught.Exception.Message | Should -Match 'SHA-256 verification FAILED'
    }

    It 'fails closed with exit code 40 when -RequireSignature is set and minisign is missing' {
        Set-Content -LiteralPath $script:ShaFile -Value "$($script:RealHash)  $($script:ZipName)" -Encoding ASCII
        Mock Get-MinisignMajor { return -1 }

        $caught = $null
        try {
            Verify-BinaryDownloads `
                -ZipFile $script:ZipFile `
                -ZipName $script:ZipName `
                -ShaFile $script:ShaFile `
                -ShaName 'SHA256SUMS' `
                -MinisigUrl 'https://example.invalid/SHA256SUMS.minisig' `
                -TmpDir $script:Tmp `
                -RequireSignature $true `
                -SkipAttestation $true `
                -RequireAttestation $false `
                -RepoSlug 'androxylo/audiophile_player'
        } catch {
            $caught = $_
        }

        $caught | Should -Not -BeNullOrEmpty
        $caught.Exception.Data['ExitCode'] | Should -Be 40
        $caught.Exception.Message | Should -Match 'Minisign >= 2.0'
    }

    It 'warns and skips signature check when legacy minisign 0.x is on PATH' {
        Set-Content -LiteralPath $script:ShaFile -Value "$($script:RealHash)  $($script:ZipName)" -Encoding ASCII
        Mock Get-MinisignMajor { return 0 }
        Mock Write-Warn {}

        $hash = Verify-BinaryDownloads `
            -ZipFile $script:ZipFile `
            -ZipName $script:ZipName `
            -ShaFile $script:ShaFile `
            -ShaName 'SHA256SUMS' `
            -MinisigUrl 'https://example.invalid/SHA256SUMS.minisig' `
            -TmpDir $script:Tmp `
            -RequireSignature $false `
            -SkipAttestation $true `
            -RequireAttestation $false `
            -RepoSlug 'androxylo/audiophile_player'

        $hash | Should -Be $script:RealHash
        Should -Invoke Write-Warn -Times 1 -ParameterFilter { $Msg -match 'older than 2.0' }
    }

    It 'falls back to direct latest/download/SHA256SUMS when GitHub API rate-limits' {
        Mock Invoke-RestMethod { throw '403 rate limit exceeded' }
        Mock Write-Warn {}
        Mock Invoke-WebRequest {
            return [pscustomobject]@{
                Content = "$($script:RealHash)  audiophile-player-v0.7.3-win-x64.zip`n"
            }
        }

        $meta = Resolve-ReleaseMetadata -RepoSlug 'androxylo/audiophile_player' -Ref 'latest'
        $meta.tag_name | Should -Be 'v0.7.3'
        $meta.zip_name | Should -Be 'audiophile-player-v0.7.3-win-x64.zip'
        $meta.zip_url | Should -Be 'https://github.com/androxylo/audiophile_player/releases/download/v0.7.3/audiophile-player-v0.7.3-win-x64.zip'
        $meta.sha_url | Should -Be 'https://github.com/androxylo/audiophile_player/releases/download/v0.7.3/SHA256SUMS'
    }
}

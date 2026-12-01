<#
.SYNOPSIS
    Release helpers for NoiseToggle Clip Studio.

.DESCRIPTION
    Keeps the GitHub Actions release workflow small and keeps the manifest,
    signing and checksum steps testable from a developer shell.

    Actions:
      ValidateTag  Fail unless -Tag is a stable vMAJOR.MINOR.PATCH tag equal to
                   [workspace.package].version in Cargo.toml. Prints the bare
                   version to stdout.
      Prepare      Build update-manifest.json from the dist executables, sign it
                   with UPDATE_SIGNING_KEY, verify it against the public key
                   embedded in the app source (via release-tool pubkey and
                   release-tool verify), then write SHA256SUMS.txt plus
                   assets.txt / expected-assets.txt for the workflow.
      ExtractNotes Write the matching "## [x.y.z]" CHANGELOG.md section to a
                   notes file. The file is empty when no section exists so the
                   workflow can fall back to GitHub-generated notes.
      VerifyAssets Compare the expected asset names with the names reported by
                   `gh release view --json assets`.

    -SkipSign supports local dry-runs; it writes the manifest and checksums but
    no signature.

    Compatible with Windows PowerShell 5.1 and PowerShell 7+.
#>
[CmdletBinding()]
param(
    [ValidateSet('Prepare', 'ValidateTag', 'ExtractNotes', 'VerifyAssets')]
    [string]$Action = 'Prepare',

    [string]$Version,
    [string]$Tag,

    [string]$DistDirectory = 'dist',
    [string]$OutputDirectory,
    [string]$ReleaseTool,

    [string]$PublicKeyFile = 'crates/clip-studio/src/update_key.rs',
    [string]$CargoToml = 'Cargo.toml',
    [string]$Changelog = 'CHANGELOG.md',
    [string]$NotesFile = 'notes.md',

    [string]$ExpectedAssetsFile,
    [string]$ActualAssetsFile,

    [switch]$SkipSign
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path

function Resolve-RepoPath {
    param([string]$Path)
    if ([string]::IsNullOrWhiteSpace($Path)) { return $Path }
    if ([System.IO.Path]::IsPathRooted($Path)) {
        return [System.IO.Path]::GetFullPath($Path)
    }
    return [System.IO.Path]::GetFullPath((Join-Path $RepoRoot $Path))
}

function Get-RepoRelativePath {
    param([string]$Path)
    $full = [System.IO.Path]::GetFullPath($Path)
    $root = $RepoRoot.TrimEnd('\', '/')
    if ($full.StartsWith($root, [System.StringComparison]::OrdinalIgnoreCase)) {
        $relative = $full.Substring($root.Length) -replace '^[\\/]+', ''
        if ($relative.Length -gt 0) { return $relative }
    }
    return $full
}

function Write-Utf8NoBom {
    param([string]$Path, [string]$Text)
    $parent = Split-Path -Parent $Path
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    $encoding = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($Path, $Text, $encoding)
}

function Read-WorkspaceVersion {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Cargo workspace manifest not found: $Path"
    }
    $inSection = $false
    $found = $null
    foreach ($line in [System.IO.File]::ReadAllLines($Path)) {
        if ($line -match '^\s*\[([^\]]+)\]\s*$') {
            $inSection = ($Matches[1].Trim() -eq 'workspace.package')
            continue
        }
        if ($inSection -and $line -match '^\s*version\s*=\s*"([^"]+)"\s*(?:#.*)?$') {
            $found = $Matches[1]
            break
        }
    }
    if ([string]::IsNullOrWhiteSpace($found)) {
        throw "No version = 'x.y.z' entry found under [workspace.package] in $Path"
    }
    return $found
}

function Test-StableVersion {
    param([string]$Value, [string]$What)
    if ($Value -notmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
        throw "$What '$Value' is not a stable MAJOR.MINOR.PATCH version. Prerelease and build-metadata versions are not published by this workflow."
    }
}

function Get-ReleaseToolPath {
    $candidate = $ReleaseTool
    if ([string]::IsNullOrWhiteSpace($candidate)) {
        $candidate = Join-Path $RepoRoot 'target/release/release-tool.exe'
        if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            throw "release-tool not found at $candidate. Build it first: cargo build --release --locked -p release-tool"
        }
        return (Resolve-Path -LiteralPath $candidate).Path
    }
    $resolved = Resolve-RepoPath $candidate
    if (Test-Path -LiteralPath $resolved -PathType Leaf) {
        return (Resolve-Path -LiteralPath $resolved).Path
    }
    $command = Get-Command $candidate -ErrorAction SilentlyContinue
    if ($command) { return $command.Source }
    throw "release-tool not found: $candidate"
}

function Invoke-ReleaseTool {
    param([string[]]$Arguments)
    & $script:ReleaseToolPath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "release-tool $($Arguments[0]) failed with exit code $LASTEXITCODE"
    }
}

function Get-EmbeddedPublicKey {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Embedded update public key source not found: $Path"
    }
    $text = [System.IO.File]::ReadAllText($Path)
    $match = [regex]::Match($text, 'UPDATE_PUBLIC_KEY_B64\s*:[^=]*=\s*"([A-Za-z0-9+/=]{43,48})"')
    if (-not $match.Success) {
        throw "Could not parse UPDATE_PUBLIC_KEY_B64 from $Path"
    }
    return $match.Groups[1].Value
}

function Invoke-ValidateTag {
    if ([string]::IsNullOrWhiteSpace($Tag)) {
        throw 'ValidateTag requires -Tag (for example v1.0.0).'
    }
    if ($Tag -notmatch '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
        throw "Tag '$Tag' is not a stable release tag of the form vMAJOR.MINOR.PATCH. Prereleases and build metadata are not published by this workflow."
    }
    $candidate = $Tag.Substring(1)
    $workspaceVersion = Read-WorkspaceVersion (Resolve-RepoPath $CargoToml)
    Test-StableVersion -Value $workspaceVersion -What 'workspace.package.version'
    if ($workspaceVersion -ne $candidate) {
        throw "Tag '$Tag' does not match [workspace.package].version '$workspaceVersion' in $CargoToml."
    }
    Write-Output $candidate
}

function Invoke-Prepare {
    $resolvedVersion = $Version
    if ([string]::IsNullOrWhiteSpace($resolvedVersion)) {
        $resolvedVersion = Read-WorkspaceVersion (Resolve-RepoPath $CargoToml)
    }
    Test-StableVersion -Value $resolvedVersion -What 'Version'

    $dist = Resolve-RepoPath $DistDirectory
    if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
        $outDir = $dist
    }
    else {
        $outDir = Resolve-RepoPath $OutputDirectory
    }
    if (-not (Test-Path -LiteralPath $dist -PathType Container)) {
        throw "Distribution directory not found: $dist"
    }
    if (-not (Test-Path -LiteralPath $outDir -PathType Container)) {
        New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    }

    $setupName = "NoiseToggleClipStudio-$resolvedVersion-x64-Setup.exe"
    $rawName = "NoiseToggleClipStudio-$resolvedVersion-x64.exe"
    $setupPath = Join-Path $dist $setupName
    $rawPath = Join-Path $dist $rawName
    foreach ($required in @($setupPath, $rawPath)) {
        if (-not (Test-Path -LiteralPath $required -PathType Leaf)) {
            throw "Release asset not found: $required"
        }
    }

    $manifestPath = Join-Path $outDir 'update-manifest.json'
    $signaturePath = Join-Path $outDir 'update-manifest.json.sig'
    $sumsPath = Join-Path $outDir 'SHA256SUMS.txt'
    $assetsListPath = Join-Path $outDir 'assets.txt'
    $expectedListPath = Join-Path $outDir 'expected-assets.txt'

    Invoke-ReleaseTool @(
        'manifest',
        '--app', 'clip-studio',
        '--repo', 'Extrautior/ClipStudio',
        '--version', $resolvedVersion,
        '--asset', "update-installer=$setupPath",
        '--out', $manifestPath
    )

    if (-not $SkipSign) {
        if ([string]::IsNullOrWhiteSpace($env:UPDATE_SIGNING_KEY)) {
            throw 'The UPDATE_SIGNING_KEY secret is not configured for Extrautior/ClipStudio. Add it under Settings > Secrets and variables > Actions before releasing.'
        }
        $resolvedPublicKeyFile = Resolve-RepoPath $PublicKeyFile
        $embeddedKey = Get-EmbeddedPublicKey $resolvedPublicKeyFile
        $derivedKey = (& $script:ReleaseToolPath 'pubkey' | Out-String).Trim()
        if ($LASTEXITCODE -ne 0) {
            throw "release-tool pubkey failed with exit code $LASTEXITCODE"
        }
        if ($derivedKey -ne $embeddedKey) {
            throw "UPDATE_SIGNING_KEY does not match the public key embedded in $resolvedPublicKeyFile (derived '$derivedKey', expected '$embeddedKey'). Refusing to release."
        }
        Invoke-ReleaseTool @('sign', '--manifest', $manifestPath, '--out', $signaturePath)
        Invoke-ReleaseTool @('verify', '--manifest', $manifestPath, '--sig', $signaturePath, '--public-key', $embeddedKey)
        Write-Output "Verified update manifest signature against the key in $resolvedPublicKeyFile"
    }

    $sumFiles = @($setupPath, $rawPath, $manifestPath)
    $assetPaths = @($setupPath, $rawPath, $manifestPath)
    if (-not $SkipSign) {
        $sumFiles += $signaturePath
        $assetPaths += $signaturePath
    }

    Invoke-ReleaseTool (@('sha256sums', '--out', $sumsPath) + $sumFiles)

    $assetPaths += $sumsPath
    $assetNames = @($assetPaths | ForEach-Object { Split-Path -Leaf $_ })
    $assetRelativePaths = @($assetPaths | ForEach-Object { Get-RepoRelativePath $_ })
    Write-Utf8NoBom -Path $assetsListPath -Text (($assetRelativePaths -join "`n") + "`n")
    Write-Utf8NoBom -Path $expectedListPath -Text (($assetNames -join "`n") + "`n")

    Write-Output "Prepared $($assetNames.Count) release assets for NoiseToggle Clip Studio $resolvedVersion in $outDir"
}

function Invoke-ExtractNotes {
    $resolvedVersion = $Version
    if ([string]::IsNullOrWhiteSpace($resolvedVersion)) {
        $resolvedVersion = Read-WorkspaceVersion (Resolve-RepoPath $CargoToml)
    }
    $changelogPath = Resolve-RepoPath $Changelog
    $notesPath = Resolve-RepoPath $NotesFile

    if (-not (Test-Path -LiteralPath $changelogPath -PathType Leaf)) {
        Write-Utf8NoBom -Path $notesPath -Text ''
        Write-Output "No $changelogPath; the workflow will use generated release notes."
        return
    }

    $lines = [System.IO.File]::ReadAllLines($changelogPath)
    $headingPattern = '^##\s+\[?\s*v?' + [regex]::Escape($resolvedVersion) + '\s*\]?(?:\s|$)'
    $start = -1
    for ($index = 0; $index -lt $lines.Count; $index++) {
        if ($lines[$index] -match $headingPattern) {
            $start = $index
            break
        }
    }

    if ($start -lt 0) {
        Write-Utf8NoBom -Path $notesPath -Text ''
        Write-Output "No '## [$resolvedVersion]' section in $changelogPath; the workflow will use generated release notes."
        return
    }

    $body = New-Object System.Collections.Generic.List[string]
    for ($index = $start + 1; $index -lt $lines.Count; $index++) {
        if ($lines[$index] -match '^##\s') { break }
        $body.Add($lines[$index])
    }
    $text = (($body -join "`n").Trim())
    if ($text.Length -gt 0) { $text = $text + "`n" }
    Write-Utf8NoBom -Path $notesPath -Text $text
    Write-Output "Wrote release notes from $changelogPath to $notesPath"
}

function Read-AssetList {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Asset list not found: $Path"
    }
    $names = New-Object System.Collections.Generic.List[string]
    foreach ($line in [System.IO.File]::ReadAllLines($Path)) {
        $value = $line.Trim()
        if ($value.Length -gt 0) { $names.Add($value) }
    }
    return $names
}

function Invoke-VerifyAssets {
    if ([string]::IsNullOrWhiteSpace($ExpectedAssetsFile)) { throw 'VerifyAssets requires -ExpectedAssetsFile.' }
    if ([string]::IsNullOrWhiteSpace($ActualAssetsFile)) { throw 'VerifyAssets requires -ActualAssetsFile.' }
    $expected = @(Read-AssetList (Resolve-RepoPath $ExpectedAssetsFile))
    $actual = @(Read-AssetList (Resolve-RepoPath $ActualAssetsFile))

    if (($expected | Sort-Object -Unique).Count -ne $expected.Count) {
        throw 'The expected asset list contains duplicate names.'
    }
    if (($actual | Sort-Object -Unique).Count -ne $actual.Count) {
        throw 'The uploaded release contains duplicate asset names.'
    }

    $differences = @(Compare-Object -ReferenceObject @($expected | Sort-Object) -DifferenceObject @($actual | Sort-Object) -CaseSensitive)
    if ($differences.Count -gt 0) {
        $details = ($differences | ForEach-Object {
                $label = if ($_.SideIndicator -eq '<=') { 'missing from release' } else { 'unexpected in release' }
                "  ${label}: $($_.InputObject)"
            }) -join [Environment]::NewLine
        throw ("Uploaded release assets do not match the expected set:" + [Environment]::NewLine + $details)
    }
    Write-Output "Verified $($expected.Count) uploaded release asset names."
}

$script:ReleaseToolPath = $null
if ($Action -ne 'ValidateTag' -and $Action -ne 'ExtractNotes' -and $Action -ne 'VerifyAssets') {
    $script:ReleaseToolPath = Get-ReleaseToolPath
}

switch ($Action) {
    'ValidateTag' { Invoke-ValidateTag }
    'Prepare' { Invoke-Prepare }
    'ExtractNotes' { Invoke-ExtractNotes }
    'VerifyAssets' { Invoke-VerifyAssets }
}

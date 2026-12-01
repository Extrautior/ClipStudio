[CmdletBinding()]
param(
    [string]$Version,
    [string]$OutputDirectory = 'dist',
    [string]$NoticesPath,
    [string]$LicensePath,
    [string]$CargoTargetDirectory
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$Manifest = Join-Path $Root 'Cargo.toml'
if (-not (Test-Path -LiteralPath $Manifest -PathType Leaf)) {
    throw "Workspace manifest not found: $Manifest"
}

function Find-Cargo {
    $command = Get-Command cargo -ErrorAction SilentlyContinue
    if ($command) { return $command.Source }
    $candidate = Join-Path $env:USERPROFILE '.cargo/bin/cargo.exe'
    if (Test-Path -LiteralPath $candidate -PathType Leaf) { return $candidate }
    throw 'cargo was not found on PATH or under USERPROFILE/.cargo/bin.'
}

$Cargo = Find-Cargo

function Invoke-Cargo {
    param([string[]]$Arguments)
    # Cargo writes progress to stderr. Windows PowerShell 5.1 wraps native stderr
    # in NativeCommandError, which becomes terminating under ErrorActionPreference
    # 'Stop', so relax the preference only for the native invocation.
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $Cargo @Arguments 2>&1
        $code = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $previous
    }
    $output | ForEach-Object { Write-Host ([string]$_) }
    if ($code -ne 0) {
        throw "cargo $($Arguments[0]) failed with exit code $code"
    }
}

function Get-Sha256 {
    param([string]$Path)
    (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToUpperInvariant()
}

function Test-PeX64 {
    param([string]$Path)
    $stream = $null
    $reader = $null
    try {
        $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
        $reader = [IO.BinaryReader]::new($stream)
        if ($reader.ReadUInt16() -ne 0x5A4D) { return $false }
        $stream.Position = 0x3C
        $pe = $reader.ReadInt32()
        if ($pe -lt 0x40 -or $pe -gt ($stream.Length - 24)) { return $false }
        $stream.Position = $pe
        if ($reader.ReadUInt32() -ne 0x00004550) { return $false }
        return ($reader.ReadUInt16() -eq 0x8664)
    }
    catch {
        return $false
    }
    finally {
        if ($reader) { $reader.Dispose() } elseif ($stream) { $stream.Dispose() }
    }
}

function Add-BundleFile {
    param(
        [Collections.Generic.List[object]]$Files,
        [string]$RelativeName,
        [int]$Component,
        [string]$SourcePath
    )
    if (-not (Test-Path -LiteralPath $SourcePath -PathType Leaf)) {
        throw "Packaged file not found: $SourcePath"
    }
    if ($RelativeName.Length -eq 0 -or $RelativeName.Length -gt 160) {
        throw "Invalid bundle path length: $RelativeName"
    }
    $Files.Add([pscustomobject]@{
        RelativeName = $RelativeName
        Component = $Component
        SourcePath = [IO.Path]::GetFullPath($SourcePath)
        Length = ([IO.FileInfo]::new($SourcePath)).Length
        Sha256 = Get-Sha256 -Path $SourcePath
    })
}

function Write-InstallerBundle {
    param(
        [string]$Path,
        [Collections.Generic.List[object]]$Files
    )
    $stream = [IO.File]::Open($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    $writer = [IO.BinaryWriter]::new($stream, [Text.UTF8Encoding]::new($false), $true)
    try {
        $writer.Write([Text.Encoding]::ASCII.GetBytes('NTSPKG01'))
        $writer.Write([uint16]1)
        $writer.Write([uint16]0)
        $writer.Write([uint32]$Files.Count)
        foreach ($file in $Files) {
            $name = [Text.Encoding]::UTF8.GetBytes($file.RelativeName)
            $writer.Write([uint16]$name.Length)
            $writer.Write([uint16]$file.Component)
            $writer.Write([uint64]$file.Length)
            $hashBytes = [byte[]]::new(32)
            for ($i = 0; $i -lt 32; $i++) {
                $hashBytes[$i] = [Convert]::ToByte($file.Sha256.Substring($i * 2, 2), 16)
            }
            $writer.Write($hashBytes)
            $writer.Write($name)
            $source = [IO.File]::Open($file.SourcePath, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
            try { $source.CopyTo($stream) } finally { $source.Dispose() }
        }
        $writer.Write([Text.Encoding]::ASCII.GetBytes('NTSPEND1'))
        $writer.Flush()
        $stream.Flush($true)
    }
    finally {
        $writer.Dispose()
        $stream.Dispose()
    }
}

if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
    throw 'OutputDirectory must not be empty.'
}
$outFull = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath(
    $(if ([IO.Path]::IsPathRooted($OutputDirectory)) { $OutputDirectory } else { Join-Path $Root $OutputDirectory }))
if (-not (Test-Path -LiteralPath $outFull)) {
    New-Item -ItemType Directory -Path $outFull -Force | Out-Null
}

if ([string]::IsNullOrWhiteSpace($NoticesPath)) { $NoticesPath = Join-Path $Root 'THIRD_PARTY_NOTICES.md' }
if ([string]::IsNullOrWhiteSpace($LicensePath)) { $LicensePath = Join-Path $Root 'LICENSE' }
$NoticesPath = [IO.Path]::GetFullPath($NoticesPath)
$LicensePath = [IO.Path]::GetFullPath($LicensePath)
if (-not (Test-Path -LiteralPath $NoticesPath -PathType Leaf)) {
    throw "THIRD_PARTY_NOTICES.md not found: $NoticesPath (pass -NoticesPath)."
}
if (-not (Test-Path -LiteralPath $LicensePath -PathType Leaf)) {
    throw "LICENSE not found: $LicensePath (pass -LicensePath)."
}

$oldTarget = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
$oldPayload = [Environment]::GetEnvironmentVariable('CLIP_STUDIO_INSTALLER_PAYLOAD', 'Process')
$bundlePath = $null
Push-Location $Root
try {
    if (-not [string]::IsNullOrWhiteSpace($CargoTargetDirectory)) {
        $env:CARGO_TARGET_DIR = $CargoTargetDirectory
    }
    $metadataText = (& $Cargo metadata --manifest-path $Manifest --format-version 1 --no-deps --locked) -join [Environment]::NewLine
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed with exit code $LASTEXITCODE" }
    $metadata = $metadataText | ConvertFrom-Json
    $appPackage = @($metadata.packages | Where-Object { $_.name -eq 'noisetoggle-clip-studio' })
    if ($appPackage.Count -ne 1) { throw 'Workspace package noisetoggle-clip-studio not found exactly once.' }
    if ([string]::IsNullOrWhiteSpace($Version)) { $Version = [string]$appPackage[0].version }
    if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "Version must be plain semver (got '$Version')." }

    $installerPackage = @($metadata.packages | Where-Object { $_.name -eq 'clip-studio-installer' })
    if ($installerPackage.Count -ne 1) { throw 'Workspace package clip-studio-installer not found exactly once.' }
    if (-not ($installerPackage[0].features.PSObject.Properties.Name -contains 'packaged')) {
        throw 'clip-studio-installer does not expose the packaged feature.'
    }

    $targetDir = [IO.Path]::GetFullPath([string]$metadata.target_directory)
    $releaseDir = Join-Path $targetDir 'release'
    $appPath = Join-Path $releaseDir 'NoiseToggleClipStudio.exe'
    $setupBuilt = Join-Path $releaseDir 'ClipStudioSetup.exe'

    Invoke-Cargo -Arguments @('build', '--manifest-path', $Manifest, '--release', '--locked', '-p', 'noisetoggle-clip-studio', '--bin', 'NoiseToggleClipStudio')
    if (-not (Test-Path -LiteralPath $appPath -PathType Leaf)) { throw "Expected application binary not found: $appPath" }
    if (-not (Test-PeX64 -Path $appPath)) { throw "Clip Studio executable is not x64 PE: $appPath" }

    $files = [Collections.Generic.List[object]]::new()
    Add-BundleFile -Files $files -RelativeName 'NoiseToggleClipStudio.exe' -Component 1 -SourcePath $appPath
    Add-BundleFile -Files $files -RelativeName 'THIRD_PARTY_NOTICES.md' -Component 1 -SourcePath $NoticesPath
    Add-BundleFile -Files $files -RelativeName 'LICENSE' -Component 1 -SourcePath $LicensePath
    $licensesDirectory = Join-Path $Root 'licenses'
    if (Test-Path -LiteralPath $licensesDirectory -PathType Container) {
        Get-ChildItem -LiteralPath $licensesDirectory -Recurse -File | ForEach-Object {
            $relative = $_.FullName.Substring($licensesDirectory.Length + 1).Replace([IO.Path]::DirectorySeparatorChar, '/')
            Add-BundleFile -Files $files -RelativeName "licenses/$relative" -Component 1 -SourcePath $_.FullName
        }
    }

    $runId = [Guid]::NewGuid().ToString('N')
    $bundlePath = Join-Path $targetDir "clip-studio-installer-payload-$runId.ntpkg"
    Write-InstallerBundle -Path $bundlePath -Files $files
    [Environment]::SetEnvironmentVariable('CLIP_STUDIO_INSTALLER_PAYLOAD', $bundlePath, 'Process')

    Invoke-Cargo -Arguments @('build', '--manifest-path', $Manifest, '--release', '--locked', '-p', 'clip-studio-installer', '--bin', 'ClipStudioSetup', '--features', 'clip-studio-installer/packaged')
    if (-not (Test-Path -LiteralPath $setupBuilt -PathType Leaf)) { throw "Expected installer binary not found: $setupBuilt" }
    if (-not (Test-PeX64 -Path $setupBuilt)) { throw "Installer is not x64 PE: $setupBuilt" }

    $appOut = Join-Path $outFull "NoiseToggleClipStudio-$Version-x64.exe"
    $setupOut = Join-Path $outFull "NoiseToggleClipStudio-$Version-x64-Setup.exe"
    Copy-Item -LiteralPath $appPath -Destination $appOut -Force
    Copy-Item -LiteralPath $setupBuilt -Destination $setupOut -Force

    Write-Host ("SHA256 {0}  {1}" -f (Get-Sha256 -Path $appOut), $appOut)
    Write-Host ("SHA256 {0}  {1}" -f (Get-Sha256 -Path $setupOut), $setupOut)
    Write-Host "Clip Studio release artifacts written to $outFull"
}
finally {
    [Environment]::SetEnvironmentVariable('CLIP_STUDIO_INSTALLER_PAYLOAD', $oldPayload, 'Process')
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $oldTarget, 'Process')
    Pop-Location
    if ($bundlePath -and (Test-Path -LiteralPath $bundlePath -PathType Leaf)) {
        $bundleFull = [IO.Path]::GetFullPath($bundlePath)
        $targetRoot = [IO.Path]::GetFullPath($targetDir) + [IO.Path]::DirectorySeparatorChar
        if ($bundleFull.StartsWith($targetRoot, [StringComparison]::OrdinalIgnoreCase)) {
            Remove-Item -LiteralPath $bundleFull -Force
        }
    }
}

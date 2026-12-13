<#
.SYNOPSIS
One-click LLVM Profile-Guided Optimization (PGO) build helper for DAIRI.
.DESCRIPTION
Automates the three LLVM PGO stages on top of scripts\build-release.ps1:
  1. -Step Generate : Builds an instrumented dairi.exe emitting .profraw files into -ProfileDir.
  2. -Step Merge    : Locates llvm-profdata.exe from the active Rust toolchain and merges .profraw -> dairi.profdata.
  3. -Step Build    : Builds the final PGO-optimized DAIRI release using -PgoUse dairi.profdata.
.PARAMETER Step
Which PGO stage to execute: Generate, Merge, Build, or MergeAndBuild.
.PARAMETER TargetCpu
Target CPU microarchitecture forwarded to build-release.ps1 (default: x86-64-v3).
.PARAMETER ProfileDir
Directory where .profraw profile dumps and merged dairi.profdata are stored (default: target\pgo).
.PARAMETER TargetDir
Optional Cargo target directory forwarded to build-release.ps1.
.PARAMETER SkipInstaller
Forwarded to build-release.ps1 to skip NSIS installer generation.
.PARAMETER AllowDirty
Forwarded to build-release.ps1 for local uncommitted checkouts.
.EXAMPLE
.\scripts\pgo-build.ps1 -Step Generate -TargetCpu native -AllowDirty -SkipInstaller
.EXAMPLE
.\scripts\pgo-build.ps1 -Step MergeAndBuild -TargetCpu native -AllowDirty -SkipInstaller
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('Generate', 'Merge', 'Build', 'MergeAndBuild')]
    [string]$Step,
    [ValidateSet('x86-64-v3', 'native', 'znver2', 'znver3', 'znver4', 'znver5', 'alderlake', 'raptorlake')]
    [string]$TargetCpu = 'x86-64-v3',
    [string]$ProfileDir,
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [switch]$SkipInstaller,
    [switch]$AllowDirty
)

$ErrorActionPreference = 'Stop'

$repo = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..')).FullName
$buildRelease = Join-Path $PSScriptRoot 'build-release.ps1'
if (-not $ProfileDir) {
    $ProfileDir = Join-Path $repo 'target\pgo'
}
$ProfileDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ProfileDir)
$mergedProfile = Join-Path $ProfileDir 'dairi.profdata'

function Find-LlvmProfdata {
    if ($env:LLVM_PROFDATA -and (Test-Path -LiteralPath $env:LLVM_PROFDATA -PathType Leaf)) {
        return $env:LLVM_PROFDATA
    }
    $cmd = Get-Command -Name llvm-profdata.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) { return $cmd.Source }

    $sysroot = (& rustc --print sysroot 2>$null).Trim()
    if ($sysroot) {
        $found = Get-ChildItem -LiteralPath $sysroot -Recurse -Filter 'llvm-profdata.exe' -ErrorAction SilentlyContinue |
            Select-Object -First 1
        if ($found) { return $found.FullName }
    }
    throw "llvm-profdata.exe not found. Run 'rustup component add llvm-tools-preview' or set LLVM_PROFDATA."
}

function Invoke-MergeProfiles {
    if (-not (Test-Path -LiteralPath $ProfileDir -PathType Container)) {
        throw "Profile directory '$ProfileDir' does not exist. Run -Step Generate and play a training session first."
    }
    $rawFiles = @(Get-ChildItem -LiteralPath $ProfileDir -Filter '*.profraw' -File -ErrorAction SilentlyContinue)
    if ($rawFiles.Count -eq 0) {
        throw "No .profraw files found in '$ProfileDir'. Run the instrumented dairi.exe for 2-5 minutes of city gameplay first."
    }
    $profdataTool = Find-LlvmProfdata
    Write-Host "Merging $($rawFiles.Count) profile(s) with $profdataTool -> $mergedProfile"
    $args = @('merge', '-o', $mergedProfile) + ($rawFiles | ForEach-Object { $_.FullName })
    & $profdataTool @args
    if ($LASTEXITCODE -ne 0) {
        throw "llvm-profdata merge failed with exit code $LASTEXITCODE."
    }
    Write-Host "Merged PGO profile ready: $mergedProfile"
}

$commonArgs = @{
    TargetCpu = $TargetCpu
}
if ($TargetDir) { $commonArgs['TargetDir'] = $TargetDir }
if ($SkipInstaller) { $commonArgs['SkipInstaller'] = $true }
if ($AllowDirty) { $commonArgs['AllowDirty'] = $true }

switch ($Step) {
    'Generate' {
        New-Item -ItemType Directory -Force -Path $ProfileDir | Out-Null
        Get-ChildItem -LiteralPath $ProfileDir -Filter '*.profraw' -File -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
        Write-Host "Building PGO-instrumented DAIRI -> profiles will be written to $ProfileDir"
        & $buildRelease @commonArgs -PgoGenerate $ProfileDir
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        Write-Host ''
        Write-Host "Next steps:"
        Write-Host "  1. Run the instrumented dairi.exe and drive through the city for 2-5 minutes, then exit cleanly."
        Write-Host "  2. Run: .\scripts\pgo-build.ps1 -Step MergeAndBuild -TargetCpu $TargetCpu -ProfileDir `"$ProfileDir`""
    }
    'Merge' {
        Invoke-MergeProfiles
    }
    'Build' {
        if (-not (Test-Path -LiteralPath $mergedProfile -PathType Leaf)) {
            throw "Merged profile '$mergedProfile' not found. Run -Step Merge or -Step MergeAndBuild first."
        }
        Write-Host "Building PGO-optimized DAIRI using $mergedProfile"
        & $buildRelease @commonArgs -PgoUse $mergedProfile
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    'MergeAndBuild' {
        Invoke-MergeProfiles
        Write-Host "Building PGO-optimized DAIRI using $mergedProfile"
        & $buildRelease @commonArgs -PgoUse $mergedProfile
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
}

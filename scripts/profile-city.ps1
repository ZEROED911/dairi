#requires -Version 5.1

<#
.SYNOPSIS
Records a CPU and GPU profile of the running title with Windows Performance Recorder.
.DESCRIPTION
Starts WPR with its CPU and GPU profiles in file mode, records for -Seconds
(60 by default) while you drive through the city, then stops and writes the
trace to -Output. Run it from an elevated PowerShell with the title already
in the world: start the script, switch to the title, and drive.

Read the trace with scripts\analyze-profile.ps1, or open it in Windows
Performance Analyzer. No change to translation or to the title's CPU path
is made without such a profile.
.PARAMETER Seconds
How long to record, 10 to 600 seconds.
.PARAMETER Output
The .etl file to write. Defaults to dairi-city-<date>-<time>.etl in the
current folder.
.EXAMPLE
.\scripts\profile-city.ps1
.EXAMPLE
.\scripts\profile-city.ps1 -Seconds 90 -Output D:\traces\city.etl
#>
[CmdletBinding()]
param(
    [ValidateRange(10, 600)]
    [int]$Seconds = 60,
    [string]$Output = ''
)

$ErrorActionPreference = 'Stop'

$principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'WPR needs an elevated PowerShell (Run as administrator).'
}

$wpr = Get-Command wpr.exe -ErrorAction SilentlyContinue
if (-not $wpr) {
    throw 'wpr.exe was not found. It ships with Windows 10 and 11 (System32) and with the Windows Performance Toolkit.'
}

if (-not $Output) {
    $Output = Join-Path (Get-Location) ("dairi-city-{0}.etl" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
}
$Output = [IO.Path]::GetFullPath($Output)
$folder = Split-Path -Parent $Output
if (-not (Test-Path -LiteralPath $folder)) {
    New-Item -ItemType Directory -Path $folder | Out-Null
}

if (-not (Get-Process -Name 'dairi' -ErrorAction SilentlyContinue)) {
    Write-Warning 'dairi.exe is not running: the trace will not hold the title.'
}

function Invoke-Wpr([string[]]$Arguments) {
    Write-Host "wpr $($Arguments -join ' ')"
    & $wpr.Source @Arguments
    if ($LASTEXITCODE -ne 0) { throw "wpr $($Arguments[0]) failed with exit code $LASTEXITCODE." }
}

function Stop-Wpr {
    # wpr -cancel prints to stderr when nothing is recording; with
    # $ErrorActionPreference = 'Stop', Windows PowerShell 5.1 turns that into an error.
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { & $wpr.Source -cancel *> $null } finally { $ErrorActionPreference = $previous }
}

# A recording left running by an earlier run would refuse the start.
Stop-Wpr

Invoke-Wpr @('-start', 'CPU', '-start', 'GPU', '-filemode')
$stopped = $false
try {
    for ($left = $Seconds; $left -gt 0; $left--) {
        Write-Progress -Activity 'Recording the title (drive through the city)' -Status "$left s left" `
            -PercentComplete ((($Seconds - $left) * 100) / $Seconds)
        Start-Sleep -Seconds 1
    }
    Write-Progress -Activity 'Recording the title' -Completed
    Invoke-Wpr @('-stop', $Output)
    $stopped = $true
} finally {
    if (-not $stopped) {
        Stop-Wpr
    }
}

Write-Host "Trace written: $Output"
Write-Host "Summarize it with: .\scripts\analyze-profile.ps1 -Trace `"$Output`""

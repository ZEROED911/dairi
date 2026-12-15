#requires -Version 5.1

<#
.SYNOPSIS
Records a short CPU profile of the running title with Windows Performance Recorder.
.DESCRIPTION
Starts WPR with the narrow profile next to this script (dairi-city.wprp:
CPU samples and context switches, both with stacks; no disk, network or GPU
providers) in file mode, records for -Seconds (30 by default) while you
drive through the city, then stops and writes the trace to -Output. Run it
from an elevated PowerShell with the title already in the world: start the
script, switch to the title, and drive.

It also writes <trace>.threads.csv: the id and name of every thread of
dairi.exe at the end of the recording (the trace itself holds no thread
names), which analyze-profile.ps1 uses to group threads.

Only wpr.exe is needed to record; it ships with Windows. Reading the trace
needs the Windows Performance Toolkit (analyze-profile.ps1), which may be
on another PC: copy the .etl and the .threads.csv there.

The trace is about 150 MB per second on a busy 16-thread PC before it is
compressed: record 30 seconds, not minutes.
.PARAMETER Seconds
How long to record, 10 to 300 seconds. The recording begins when the
countdown starts, so 30 is a sample of 30 seconds of driving.
.PARAMETER Output
The .etl file to write. Defaults to dairi-city-<date>-<time>.etl in the
current folder.
.PARAMETER Stock
Record with WPR's stock CPU and GPU profiles instead of the narrow one
(about ten times larger traces; for a GPU timeline in Windows Performance
Analyzer).
.EXAMPLE
.\scripts\profile-city.ps1
.EXAMPLE
.\scripts\profile-city.ps1 -Seconds 20 -Output D:\traces\city.etl
#>
[CmdletBinding()]
param(
    [ValidateRange(10, 300)]
    [int]$Seconds = 30,
    [string]$Output = '',
    [switch]$Stock
)

$ErrorActionPreference = 'Stop'

$principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'WPR needs an elevated PowerShell (Run as administrator).'
}

$wpr = Get-Command wpr.exe -ErrorAction SilentlyContinue
if (-not $wpr) {
    throw 'wpr.exe was not found. It ships with Windows 10 and 11 (System32).'
}

$profileFile = Join-Path $PSScriptRoot 'dairi-city.wprp'
if (-not $Stock -and -not (Test-Path -LiteralPath $profileFile)) {
    throw "The recording profile $profileFile is missing; run with -Stock to use WPR's own."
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

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class DairiThreads {
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr OpenThread(uint access, bool inherit, uint id);
    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")]
    static extern int GetThreadDescription(IntPtr thread, out IntPtr description);
    [DllImport("kernel32.dll")]
    static extern IntPtr LocalFree(IntPtr memory);
    // THREAD_QUERY_LIMITED_INFORMATION
    public static string Name(uint id) {
        IntPtr handle = OpenThread(0x0800, false, id);
        if (handle == IntPtr.Zero) return "";
        try {
            IntPtr text;
            if (GetThreadDescription(handle, out text) < 0 || text == IntPtr.Zero) return "";
            try { return Marshal.PtrToStringUni(text) ?? ""; } finally { LocalFree(text); }
        } finally { CloseHandle(handle); }
    }
}
'@

# A recording left running by an earlier run would refuse the start.
Stop-Wpr

if ($Stock) {
    Invoke-Wpr @('-start', 'CPU', '-start', 'GPU', '-filemode')
} else {
    Invoke-Wpr @('-start', "$profileFile!DairiCity", '-filemode')
}
$stopped = $false
try {
    for ($left = $Seconds; $left -gt 0; $left--) {
        Write-Progress -Activity 'Recording the title (drive through the city)' -Status "$left s left" `
            -PercentComplete ((($Seconds - $left) * 100) / $Seconds)
        Start-Sleep -Seconds 1
    }
    Write-Progress -Activity 'Recording the title' -Completed
    # The names are read before the stop: the stop can take a minute, and
    # the title may be closed meanwhile.
    $threadsFile = [IO.Path]::ChangeExtension($Output, 'threads.csv')
    $rows = foreach ($process in @(Get-Process -Name 'dairi' -ErrorAction SilentlyContinue)) {
        foreach ($thread in $process.Threads) {
            [pscustomobject]@{
                Pid      = $process.Id
                Tid      = $thread.Id
                Name     = [DairiThreads]::Name([uint32]$thread.Id)
                Priority = $thread.BasePriority
            }
        }
    }
    if ($rows) { $rows | Export-Csv -LiteralPath $threadsFile -NoTypeInformation -Encoding UTF8 }
    Invoke-Wpr @('-stop', $Output)
    $stopped = $true
} finally {
    if (-not $stopped) {
        Stop-Wpr
    }
}

Write-Host "Trace written: $Output"
if (Test-Path -LiteralPath $threadsFile) { Write-Host "Thread names:  $threadsFile" }
Write-Host "Summarize it with: .\scripts\analyze-profile.ps1 -Trace `"$Output`""

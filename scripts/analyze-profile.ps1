#requires -Version 5.1

<#
.SYNOPSIS
Summarizes a trace from scripts\profile-city.ps1: where the title's CPU time
went, its CPU use second by second, its context switches and its hard faults.
.DESCRIPTION
Runs the Windows Performance Toolkit's xperf over the trace and writes four
reports next to it:
  <trace>.profile.txt    CPU samples by process and module (by function when
                         -Symbols is given and symbols resolve)
  <trace>.util.txt       CPU use per second
  <trace>.cswitch.txt    context switches by process and thread
  <trace>.hardfault.txt  hard page faults by process and file
Then it prints the modules of dairi.exe that took the most samples. The
reports are what a change to translation or to the title's CPU path is
judged by; read them, or open the trace in Windows Performance Analyzer for
stacks.
.PARAMETER Trace
The .etl file profile-city.ps1 wrote.
.PARAMETER Process
The process to summarize. dairi.exe by default.
.PARAMETER Top
How many of its modules to print.
.PARAMETER Symbols
Resolve function names (slow on a first run: symbols are downloaded to
the cache _NT_SYMBOL_PATH names, or the Microsoft symbol server's default).
.EXAMPLE
.\scripts\analyze-profile.ps1 -Trace .\dairi-city-20261215-101500.etl
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Trace,
    [string]$Process = 'dairi.exe',
    [ValidateRange(1, 200)]
    [int]$Top = 25,
    [switch]$Symbols
)

$ErrorActionPreference = 'Stop'

$Trace = [IO.Path]::GetFullPath($Trace)
if (-not (Test-Path -LiteralPath $Trace)) { throw "No trace at $Trace." }

$xperf = Get-Command xperf.exe -ErrorAction SilentlyContinue
if (-not $xperf) {
    $kit = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Windows Performance Toolkit\xperf.exe'
    if (Test-Path -LiteralPath $kit) { $xperf = Get-Command $kit }
}
if (-not $xperf) {
    throw 'xperf.exe was not found. Install the Windows Performance Toolkit (Windows ADK), or open the trace in Windows Performance Analyzer.'
}

function Invoke-Xperf([string]$Report, [string[]]$Action) {
    $out = "$Trace.$Report.txt"
    $arguments = @('-i', $Trace, '-o', $out)
    if ($Symbols) { $arguments += '-symbols' }
    $arguments += @('-a') + $Action
    Write-Host "xperf $($arguments -join ' ')"
    & $xperf.Source @arguments | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "xperf -a $($Action[0]) failed with exit code $LASTEXITCODE." }
    $out
}

$samples = Invoke-Xperf 'profile' @('profile', '-detail')
$util = Invoke-Xperf 'util' @('profile', '-util', '1')
$cswitch = Invoke-Xperf 'cswitch' @('cswitch')
$hard = Invoke-Xperf 'hardfault' @('hardfault')

# The detail report lists, per process, its samples by module (or function):
# lines of a count, a share and a name under the process's own line.
$name = [regex]::Escape($Process)
$inProcess = $false
$rows = New-Object System.Collections.Generic.List[object]
foreach ($line in Get-Content -LiteralPath $samples) {
    if ($line -match '^\S' -and $line -match '\(\s*\d+\)') {
        $inProcess = $line -match $name
        continue
    }
    if ($inProcess -and $line -match '^\s+(\d+)\s+([\d.]+)\s*%?\s+(.+?)\s*$') {
        $rows.Add([pscustomobject]@{ Samples = [int64]$Matches[1]; Share = [double]$Matches[2]; Module = $Matches[3] })
    }
}

if ($rows.Count -eq 0) {
    Write-Warning "No samples of $Process were found in $samples; read it whole, or open the trace in Windows Performance Analyzer."
} else {
    Write-Host ''
    Write-Host "Most sampled in ${Process}:"
    $rows | Sort-Object Samples -Descending | Select-Object -First $Top |
        Format-Table -AutoSize Samples, Share, Module | Out-String | Write-Host
}

Write-Host 'Reports:'
foreach ($report in @($samples, $util, $cswitch, $hard)) { Write-Host "  $report" }

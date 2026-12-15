#requires -Version 5.1

<#
.SYNOPSIS
Turns launcher.log into a one-page report: sessions, build, summary values,
what held the frames back, hitch causes, and warnings by kind with counts.
.DESCRIPTION
Reads the launcher's log (the one the Diagnostics button of the launcher
bundles, or any launcher.log) and prints, for each play session in it:
  - the build, the start and the length;
  - what limited the session (limit=, from v2.2.0), the frame rate, the waits
    and the memory figures of its SESSION SUMMARY;
  - how many hitches there were, by the longest step of each (the layer
    times prep, waiting for lists, pipelines, the card, the swap chain and
    the rest) and how many no step explains;
  - warnings, by kind with counts (a kind is a message with its numbers and
    addresses left out).
Folder names and user names are replaced in what it prints, so the report is
safe to share. Nothing is read from the log but the lines it names.
.PARAMETER Log
The log to read. The newest launcher.log under %APPDATA%\app.dairi.launcher
(or the folder given) by default.
.PARAMETER Output
Also write the report to this file.
.PARAMETER Top
How many warning kinds and hitch causes to list per session.
.EXAMPLE
.\scripts\report-log.ps1 -Log C:\Users\me\Downloads\launcher.log
#>
[CmdletBinding()]
param(
    [string]$Log = '',
    [string]$Output = '',
    [ValidateRange(1, 100)]
    [int]$Top = 12
)

$ErrorActionPreference = 'Stop'

if (-not $Log) {
    $root = Join-Path $env:APPDATA 'app.dairi.launcher'
    $found = if (Test-Path -LiteralPath $root) {
        Get-ChildItem -LiteralPath $root -Recurse -Filter 'launcher*.log' -File -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
    }
    if (-not $found) { throw "No launcher.log found under $root; give one with -Log." }
    $Log = $found.FullName
}
if (-not (Test-Path -LiteralPath $Log)) { throw "No log at $Log." }

# What leaves this script has no user name and no folder.
function Hide-Paths([string]$Text) {
    $Text = [regex]::Replace($Text, '(?i)[a-z]:\\users\\[^\\\s"'']+', 'C:\Users\<user>')
    $Text = [regex]::Replace($Text, '(?i)\b[a-z]:\\[^\s"'']+', '<path>')
    [regex]::Replace($Text, '(?i)\\\\[^\s"'']+\\[^\s"'']+', '<share>')
}

# A warning's kind: its target and its words, with numbers, addresses and
# quoted values left out.
function Get-Kind([string]$Target, [string]$Message) {
    $m = $Message -replace '0x[0-9a-fA-F]+', 'N' -replace '\b\d+(s|ms|us)\b', 'N' -replace '\b\d+(\.\d+)?\b', 'N' -replace '\{[^}]*\}', '{..}' -replace '"[^"]*"', '".."'
    $m = ($m -split '\s+' | Select-Object -First 14) -join ' '
    if ($m.Length -gt 110) { $m = $m.Substring(0, 110) }
    "$Target`: $m"
}

$sessions = New-Object System.Collections.Generic.List[object]
$current = $null
function New-Session([string]$Header) {
    [pscustomobject]@{
        Header   = $Header
        Build    = ''
        First    = ''
        Last     = ''
        Summary  = $null
        Hitches  = 0
        Causes   = @{}
        Warnings = @{}
        Lines    = 0
    }
}

$stamp = '^\[(?:stderr|stdout)\]\s+(?<ts>\d{4}-\d\d-\d\dT[\d:.]+Z)\s+(?<level>[A-Z]+)\s+(?<target>[\w:]+):\s(?<msg>.*)$'
$stepKeys = 'present_ms', 'dlssfg_ms', 'prep_ms', 'pre_prep_ms', 'gpu_wait_ms', 'thin_wait_ms', 'reflex_ms', 'frame_wait_ms', 'heapfeed_ms', 'pso_wait_ms'

foreach ($raw in [IO.File]::ReadLines($Log)) {
    if ($raw.StartsWith('[launcher] Play')) {
        $current = New-Session $raw
        $sessions.Add($current)
        continue
    }
    if ($null -eq $current) {
        if ($raw -match 'DAIRI-BUILD-ID|SESSION SUMMARY|hitch:') { $current = New-Session '(before the first Play line)'; $sessions.Add($current) } else { continue }
    }
    $current.Lines++
    $m = [regex]::Match($raw, $stamp)
    if ($m.Success) {
        if (-not $current.First) { $current.First = $m.Groups['ts'].Value }
        $current.Last = $m.Groups['ts'].Value
        $msg = $m.Groups['msg'].Value
        if ($msg -match 'DAIRI-BUILD-ID:([0-9a-f]+-\d+)') { $current.Build = $Matches[1] }
        elseif ($msg.StartsWith('SESSION SUMMARY:')) {
            $values = [ordered]@{}
            foreach ($pair in [regex]::Matches($msg, '(?<k>[a-z0-9_]+)=(?<v>\[[^\]]*\]|\S+)')) { $values[$pair.Groups['k'].Value] = $pair.Groups['v'].Value }
            $current.Summary = $values
        }
        elseif ($m.Groups['level'].Value -eq 'WARN') {
            if ($msg.StartsWith('hitch:')) {
                $current.Hitches++
                $v = @{}
                foreach ($pair in [regex]::Matches($msg, '(?<k>[a-z_]+_ms)=(?<v>-?[\d.]+)')) { $v[$pair.Groups['k'].Value] = [double]$pair.Groups['v'].Value }
                $dt = if ($v.ContainsKey('dt_ms')) { $v['dt_ms'] } else { 0 }
                $cause = 'unaccounted'
                $best = 0
                foreach ($k in $stepKeys) { if ($v.ContainsKey($k) -and $v[$k] -gt $best) { $best = $v[$k]; $cause = $k -replace '_ms$', '' } }
                if ($best -lt 0.5 * $dt) { $cause = 'unaccounted' }
                $current.Causes[$cause] = 1 + [int]$current.Causes[$cause]
            } else {
                $kind = Get-Kind $m.Groups['target'].Value $msg
                $current.Warnings[$kind] = 1 + [int]$current.Warnings[$kind]
            }
        }
    }
}

$out = New-Object System.Collections.Generic.List[string]
$out.Add("DAIRI log report: $(Split-Path -Leaf $Log), $($sessions.Count) session(s)")
$out.Add('')
$n = 0
foreach ($s in $sessions) {
    $n++
    $sum = $s.Summary
    $out.Add(('=' * 72))
    $out.Add("Session $n  build $($s.Build)  $($s.First) .. $($s.Last)")
    if ($null -eq $sum -and $s.Lines -eq 0) {
        $out.Add('  Nothing was logged after the Play line: the title did not start, or the log was cut.')
    } elseif ($null -eq $sum) {
        $out.Add('  No SESSION SUMMARY: the title did not end cleanly (a crash, a kill) or the log was cut.')
    } else {
        $pick = { param($k) if ($sum.Contains($k)) { $sum[$k] } else { '-' } }
        $out.Add("  limit        $(& $pick 'limit')   (cpu, cpu_shared, gpu, vram, memory, streaming, unclear; v2.2.0 and later)")
        $out.Add("  frames       $(& $pick 'secs') s  avg $(& $pick 'fps_avg')  median $(& $pick 'fps_med')  p10 $(& $pick 'fps_p10')  1% low $(& $pick 'fps_low1')  0.1% low $(& $pick 'fps_low01')")
        $out.Add("  per frame    prep $(& $pick 'prep_ms') ms  thin wait $(& $pick 'thin_wait_ms') ms  heap feed $(& $pick 'heapfeed_ms') ms  gpu wait $(& $pick 'gpu_wait_ms') ms  draws $(& $pick 'draws_avg')")
        $out.Add("  hitches      severe $(& $pick 'severe_hitches')  unaccounted $(& $pick 'hitches_unaccounted') (longest $(& $pick 'unaccounted_ms_most') ms)")
        $out.Add("  streaming    dstorage queue most $(& $pick 'dstorage_queue_most_ms') ms  mips inline queued $(& $pick 'mips_inline_queued')  residency cpu waits $(& $pick 'residency_cpu_waits')")
        $out.Add("  memory       private most $(& $pick 'private_mb_most') MB  commit free least $(& $pick 'commit_free_least_mb') MB  vram emergency passes $(& $pick 'vram_emergency_passes')")
        $out.Add("  input        polls late $(& $pick 'input_polls_late')  latency p99 $(& $pick 'latency_p99_ms') ms  most $(& $pick 'latency_most_ms') ms")
        $out.Add("  processors   busy avg $(& $pick 'cpu_busy_avg_pct')%  other programs avg $(& $pick 'cpu_others_avg_pct')% (most $(& $pick 'cpu_others_most_pct')%)  saturated $(& $pick 'cpu_saturated_pct')% of readings")
        $out.Add("  exp flags    $(& $pick 'exp_flags')")
    }
    $out.Add("  hitches logged: $($s.Hitches)")
    foreach ($c in ($s.Causes.GetEnumerator() | Sort-Object Value -Descending | Select-Object -First $Top)) {
        $out.Add(('    {0,5}  longest step: {1}' -f $c.Value, $c.Key))
    }
    $out.Add("  warnings by kind ($($s.Warnings.Count) kinds):")
    foreach ($w in ($s.Warnings.GetEnumerator() | Sort-Object Value -Descending | Select-Object -First $Top)) {
        $out.Add(('    {0,5}  {1}' -f $w.Value, (Hide-Paths $w.Key)))
    }
    $out.Add('')
}

$text = ($out -join "`r`n")
Write-Host $text
if ($Output) {
    [IO.File]::WriteAllText([IO.Path]::GetFullPath($Output), $text)
    Write-Host "Report written: $Output"
}

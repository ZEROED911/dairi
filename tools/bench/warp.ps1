param([switch]$NoDebug,[switch]$ProbeWindow,[string[]]$Fixtures)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path "$PSScriptRoot\..\..").Path
$vc = Get-ChildItem 'C:\Program Files*\Microsoft Visual Studio\*\*\VC\Auxiliary\Build\vcvars64.bat' |
    Sort-Object FullName -Descending | Select-Object -First 1
if (!$vc) { throw 'MSVC x64 tools required' }
$bin = Join-Path $root 'target\warp'
[void][IO.Directory]::CreateDirectory($bin)
Push-Location $bin
try {
    $command = 'call "' + $vc.FullName + '" >nul && cl /nologo /EHsc /std:c++17 /O2 /W4 "' +
        $PSScriptRoot + '\warp.cpp" d3d12.lib dxgi.lib d3dcompiler.lib user32.lib /Fe:warp.exe'
    & cmd.exe /d /c $command
    if ($LASTEXITCODE) { throw 'WARP harness compilation failed' }
} finally { Pop-Location }
if (!$Fixtures -and !$NoDebug) {
    & "$bin\warp.exe" --negative
    if ($LASTEXITCODE) { throw "Negative comparison control failed" }
    & "$bin\warp.exe" --invalid-handoff
    if ($LASTEXITCODE) { throw "Negative texture handoff control failed" }
}
$flags = @()
if ($NoDebug) { $flags += '--no-debug' }
if ($ProbeWindow) {
    if ($Fixtures -or $NoDebug) { throw 'Pass ProbeWindow by itself' }
    $stdout = Join-Path $bin 'window-stdout.txt'
    $stderr = Join-Path $bin 'window-stderr.txt'
    $probe = Start-Process -FilePath "$bin\warp.exe" -ArgumentList '--present' -PassThru -WindowStyle Hidden -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    if (!$probe.WaitForExit(10000)) {
        Stop-Process -InputObject $probe -Force
        throw 'Waitable window probe timed out'
    }
    Get-Content $stdout, $stderr
    if ($probe.ExitCode) { throw "Waitable window probe failed ($($probe.ExitCode))" }
}
& "$bin\warp.exe" @flags @Fixtures
if ($LASTEXITCODE) { throw "WARP replay failed ($LASTEXITCODE)" }

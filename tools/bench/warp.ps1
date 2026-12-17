param(
    [switch]$NoDebug,
    [switch]$ProbeWindow,
    [string[]]$Fixtures,
    [uint32]$Adapter,
    [switch]$ListAdapters,
    [switch]$ProbeAdapter,
    [ValidateRange(1,1024)][uint32]$HeapMiB = 4,
    [switch]$Agility
)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path "$PSScriptRoot\..\..").Path
$vc = Get-ChildItem 'C:\Program Files*\Microsoft Visual Studio\*\*\VC\Auxiliary\Build\vcvars64.bat' |
    Sort-Object FullName -Descending | Select-Object -First 1
if (!$vc) { throw 'MSVC x64 tools required' }
$bin = Join-Path $root 'target\warp'
$native = $PSBoundParameters.ContainsKey('Adapter')
if ($ProbeWindow -and ($Fixtures -or $NoDebug -or $native -or $ListAdapters -or $ProbeAdapter -or $Agility)) {
    throw 'Pass ProbeWindow by itself'
}
if (($ListAdapters -and ($native -or $ProbeAdapter -or $Fixtures)) -or ($ProbeAdapter -and $Fixtures)) {
    throw 'Choose adapter enumeration, capability probe, or fixture replay'
}
if ($PSBoundParameters.ContainsKey('HeapMiB') -and !$ProbeAdapter) { throw 'HeapMiB requires ProbeAdapter' }
$defines = ''
if ($Agility) {
    $bin = Join-Path $bin 'agility'
    $source = Get-Content -LiteralPath (Join-Path $root 'apps/larp/src/agility.rs') -Raw
    if ($source -notmatch 'D3D12SDKVersion: u32 = (\d+);') { throw 'Could not read the shipping Agility SDK version' }
    $defines = "/DDAIRI_AGILITY_VERSION=$($Matches[1]) "
    if (!(Test-Path -LiteralPath (Join-Path $bin 'D3D12/D3D12Core.dll'))) {
        & (Join-Path $root 'scripts/get-runtimes.ps1') -Components D3D12 -Destination $bin
    }
}
[void][IO.Directory]::CreateDirectory($bin)
Push-Location $bin
try {
    $command = 'call "' + $vc.FullName + '" >nul && cl /nologo /EHsc /std:c++17 /O2 /W4 ' + $defines + '"' +
        $PSScriptRoot + '\warp.cpp" d3d12.lib dxgi.lib d3dcompiler.lib user32.lib /Fe:warp.exe'
    & cmd.exe /d /c $command
    if ($LASTEXITCODE) { throw 'WARP harness compilation failed' }
} finally { Pop-Location }
if (!$Fixtures -and !$NoDebug -and !$native -and !$ListAdapters -and !$ProbeAdapter) {
    & "$bin\warp.exe" --negative
    if ($LASTEXITCODE) { throw "Negative comparison control failed" }
    & "$bin\warp.exe" --invalid-handoff
    if ($LASTEXITCODE) { throw "Negative texture handoff control failed" }
}
$flags = @()
if ($NoDebug) { $flags += '--no-debug' }
if ($native) { $flags += '--adapter', $Adapter.ToString([Globalization.CultureInfo]::InvariantCulture) }
if ($ListAdapters) { $flags += '--list-adapters' }
if ($ProbeAdapter) { $flags += '--probe-adapter', $HeapMiB.ToString([Globalization.CultureInfo]::InvariantCulture) }
if ($ProbeWindow) {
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
if ($LASTEXITCODE) { throw "D3D12 harness failed ($LASTEXITCODE)" }

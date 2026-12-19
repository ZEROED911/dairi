param([Parameter(Mandatory)][string]$Capture, [switch]$HotPair)
$ErrorActionPreference = 'Stop'
$out = Join-Path $PSScriptRoot '..\..\target\shader-proof'
[void][IO.Directory]::CreateDirectory($out)
$missing = 0
foreach ($hash in Get-Content (Join-Path $PSScriptRoot 'hot-shaders.txt')) {
    if ($HotPair -and $hash -notin @('6800ca4531a415e8','96c9731667f957ab')) { continue }
    if ($hash -cnotmatch '^[0-9a-f]{16}$') { throw 'Invalid hash list' }
    $found = $false
    foreach ($file in Get-ChildItem -LiteralPath $Capture -File -Filter "$hash.*.dxil") {
        if (!(Test-Path -LiteralPath ($file.FullName -replace '\.dxil$','.cdxil'))) { continue }
        $assembly = & dxc.exe -dumpbin $file.FullName
        if ($LASTEXITCODE) { throw "Disassembly failed for $hash" }
        $assembly | Set-Content -Encoding utf8 (Join-Path $out ($file.Name + '.ll'))
        $found = $true
        $fetch = @($assembly | Select-String 'call .*@dx\.op\.(sample|textureLoad|textureGather)').Count
        $loops = @($assembly | Select-String 'br .*!llvm\.loop').Count
        "$hash static_texture_calls=$fetch loop_metadata=$loops"
    }
    if (!$found) { $missing++; "$hash pair=missing" }
}
if ($missing) { throw "$missing original and translation pairs unavailable" }

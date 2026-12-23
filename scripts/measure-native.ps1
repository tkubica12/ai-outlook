[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$native = Join-Path (Split-Path -Parent $PSScriptRoot) 'native'
$installer = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer'
$vs = & "$installer\vswhere.exe" -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
$cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
if (-not $cargo) { $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
$build = 'set "PATH={0};%PATH%" && call "{1}\VC\Auxiliary\Build\vcvars64.bat" >nul && cd /d "{2}" && "{3}" build --release --locked --offline --bin tomlook-acceptance --bin calendar-fixture --target-dir target' -f $installer, $vs, $native, $cargo
& $env:ComSpec /d /c $build
if ($LASTEXITCODE) { throw 'Performance build failed.' }

$fixture = Join-Path $native 'target\release\calendar-fixture.exe'
$app = Join-Path $native 'target\release\tomlook-acceptance.exe'
$run = Join-Path $env:TEMP ('tomlook-perf-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $run | Out-Null
Write-Host "Synthetic measurement reports: $run"
function Measure-Window([string]$profile, [string]$mode, [string]$name) {
    $path = Join-Path $run "$name.json"
    $arguments = '--fixture-cache --state "{0}" --legacy-root "{1}\empty" --{2}-trace "{3}"' -f $profile,$run,$mode,$path
    $process = Start-Process -FilePath $app -ArgumentList $arguments -PassThru
    if (-not $process.WaitForExit(150000)) {
        Stop-Process -Id $process.Id
        throw "Measurement timed out: $name"
    }
    if ($process.ExitCode) { throw "Measurement failed: $name" }
    $record = Get-Content -LiteralPath $path -Raw | ConvertFrom-Json
    if ($record.error -or $record.shutdown_errors.Count) { throw "$name failed: $($record.error) $($record.shutdown_errors)" }
    return $record
}

$failed = @()
foreach ($count in 200,5000) {
    $profile = Join-Path $run "tomlook-fixture-$count"
    & $fixture $profile $count | Out-Null
    if ($LASTEXITCODE) { throw 'Fixture seed failed.' }
    $starts = foreach ($trial in 1..3) {
        $record = Measure-Window $profile startup "start-$count-$trial"
        if ($record.events -ne $count -or $record.coverage_days -ne 42) { throw 'Invalid startup inventory.' }
        $record.first_calendar_frame_presented_from_process_creation_ms
    }
    $median = ($starts | Sort-Object)[1]
    $ui = Measure-Window $profile interaction "input-$count"
    $storage = & $fixture (Join-Path $run "tomlook-fixture-storage-$count") $count --measure-storage
    if ($LASTEXITCODE) { throw 'Storage measurement failed.' }
    $storage | Set-Content -LiteralPath (Join-Path $run "storage-$count.jsonl") -Encoding utf8
    $single,$bulk = $storage | ForEach-Object { $_ | ConvertFrom-Json }
    [pscustomobject]@{ Events=$count; StartupMs=$median; InputP95Ms=$ui.p95_ms; InputMaxMs=$ui.maximum_ms
        SaveMs=$single.median_ms; Save50Ms=$bulk.median_ms }
    if ($ui.expected_events -ne $count -or $ui.completed_interactions -ne 1000 -or !$ui.threshold_pass -or
        $median -le 0 -or $median -gt 2000 -or $single.batch -ne 1 -or $bulk.batch -ne 50 -or
        $single.median_ms -le 0 -or $single.median_ms -gt 250 -or $bulk.median_ms -le 0 -or $bulk.median_ms -gt 300) {
        $failed += $count
    }
}
if ($failed.Count) {
    throw "Performance budget exceeded or incomplete measurements: $($failed -join ', ') events. See $run"
}

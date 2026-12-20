# Runs in the smoke test's private installation after its earlier cores exited.
# Only the test program drives the old window. The successor uses the normal
# desktop entry point, including the real report pipe and first rendered frame.
param(
    [string]$ConfigDir, [string]$Driver, [string]$Bin, [string]$Upgrade,
    [string]$Resolver, [switch]$Retry, [switch]$VerifyDatabase,
    [string]$InitialBuild, [string]$NextBuild
)
$ErrorActionPreference = 'Stop'
$title = 'evorch'
$newGui = "$Upgrade\evorch-gui.exe"
$newCore = "$Upgrade\evorch-core.exe"
$original = "$Bin\evorch-core.exe"
if ($Retry) {
    # On its first launch the fixture exits without writing a report.
    # On the second it opens the same egui desktop as the installed GUI.
    Copy-Item -LiteralPath $Driver -Destination $newGui -Force
}
$buildLog = [IO.Path]::ChangeExtension($Resolver, 'builds')
$before = @(Get-Content -LiteralPath $buildLog).Count
& "$Bin\evorch.exe" reindex-threads --user-config $ConfigDir --wait
if ($LASTEXITCODE) { throw 'Cannot start the original Core for Update' }
$old = @(Get-Process evorch-core | Where-Object Path -EQ $original)
if ($old.Count -ne 1) { throw 'Missing original update Core' }
$null = $old[0].Handle
$resolve = ConvertTo-Json -InputObject @($Resolver, 'bundle', $Upgrade) -Compress
$target = @"
[core.restart.targets.bundle]
argv = $resolve
gui_suffix = 'evorch-gui.exe'
core_suffix = 'evorch-core.exe'
resolve_timeout_secs = 20
"@
Add-Content -LiteralPath "$ConfigDir/config.toml" -Encoding utf8NoBOM -Value ("`n" + $target + "`n")
$start = [Diagnostics.ProcessStartInfo]::new($Driver)
$start.UseShellExecute = $false
$mode = if ($Retry) { 'retry' } else { 'product' }
foreach ($arg in $ConfigDir, $original, $newGui, $mode) { $start.ArgumentList.Add($arg) }
$window = [Diagnostics.Process]::Start($start)
try {
    if (!$window.WaitForExit(90000)) { throw 'The desktop update driver timed out' }
    if ($window.ExitCode) { throw "Desktop update failed ($mode)" }
    if (!$old[0].HasExited -or $old[0].ExitCode) { throw 'Original Core did not exit cleanly' }
    $gui = @(Get-Process evorch-gui | Where-Object Path -EQ $newGui)
    $core = @(Get-Process evorch-core | Where-Object Path -EQ $newCore)
    if ($gui.Count -ne 1 -or $core.Count -ne 1) { throw 'Expected one GUI and one new Core' }
    $epoch = Wait-WorkbenchSession $gui[0]
    if (@(Get-Content -LiteralPath $buildLog).Count -ne ($before + 1)) {
        throw 'A retry must not invoke the resolver again'
    }
    if (!(Test-Path -LiteralPath "$ConfigDir/update/last.json" -PathType Leaf)) {
        throw 'Missing update record'
    }
    $gui[0].Kill()
    if (!$gui[0].WaitForExit(10000)) { throw 'Successor window did not exit' }
    $stop = & "$Bin\evorch.exe" core stop --yes --user-config $ConfigDir
    if ($LASTEXITCODE -or !($stop -match '^Seal confirmed ') -or !$core[0].WaitForExit(15000)) {
        throw 'The new Core was not available for a clean stop after the old window exited'
    }
    if ($VerifyDatabase) {
        @'
import pathlib, sqlite3, sys
with sqlite3.connect(pathlib.Path(sys.argv[1]).resolve().as_uri() + "?mode=ro", uri=True) as db:
    rows = db.execute("""
        SELECT phase, old_epoch, adopted_epoch, old_build, adopted_build
        FROM restart_transactions WHERE purpose = 'clean_stop' ORDER BY rowid
    """).fetchall()
assert len(rows) == 2, rows
update, stop = rows
assert update[0] in ("adopted", "completed") and stop[0] == "sealed", rows
assert update[1] != update[2] == stop[1] == int(sys.argv[2]), rows
assert update[3] == sys.argv[3] and update[4] == stop[3] == sys.argv[4], rows
'@ | python -I - "$ConfigDir/evorch-events.db" $epoch $InitialBuild $NextBuild
        if ($LASTEXITCODE) { throw 'Update did not adopt exactly one clean-stop seal' }
    }
    Write-Host "Workbench Update ($mode) opened the new build on epoch $epoch"
} finally {
    if (!$window.HasExited) { $window.Kill() }
    Get-Process evorch-gui -ErrorAction SilentlyContinue | Where-Object Path -EQ $newGui | Stop-Process -Force
}

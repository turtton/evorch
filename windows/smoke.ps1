# Exercise the installed layout without accessing the runner's real projects or models.
param([Parameter(Mandatory)][string]$BuildDir)
$ErrorActionPreference = 'Stop'
$root = Join-Path $env:LOCALAPPDATA ("evorch-test-" + [guid]::NewGuid())
$bin = New-Item -ItemType Directory -Path "$root/bin" -Force
$project = New-Item -ItemType Directory -Path "$root/テスト project"
foreach ($name in 'evorch', 'evorch-core', 'evorch-gui', 'evorch-offline', 'evorch-js-worker') {
    Copy-Item "$BuildDir/$name.exe" $bin
}
$env:LOCALAPPDATA = "$root/data"
$env:RUST_BACKTRACE = '1'
Push-Location $project
try {
    & "$bin/evorch-gui.exe" --help
    if ($LASTEXITCODE) { throw 'GUI argument parsing failed' }
    foreach ($iteration in 1..2) {
        $output = & "$bin/evorch.exe" reindex-threads --user-config "$root/config" --wait 2>&1
        $output | Write-Host
        if ($LASTEXITCODE) {
            # Resident Core has no handle into a client console. Repeat the
            # startup in the foreground to surface any bootstrap diagnostic.
            $diagnostic = Start-Process -FilePath "$bin/evorch-core.exe" -PassThru -NoNewWindow `
                -WorkingDirectory $project.FullName -ArgumentList '--config-dir', ('"' + $root + '\config"')
            if (!$diagnostic.WaitForExit(20000)) { $diagnostic.Kill() }
            throw "Core reindex attempt $iteration failed"
        }
        $cores = @(Get-Process evorch-core | Where-Object Path -EQ "$bin\evorch-core.exe")
        if ($cores.Count -ne 1) { throw 'Expected a single resident Core' }
        if ($iteration -eq 1) { $first = $cores[0].Id }
        elseif ($cores[0].Id -ne $first) { throw 'The second client did not reuse Core' }
    }
} finally {
    Pop-Location
    Get-Process evorch-core -ErrorAction SilentlyContinue | Where-Object Path -EQ "$bin\evorch-core.exe" | Stop-Process -Force
}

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
    # Recovery commands are connect-only, even for a fresh configuration.
    & "$bin/evorch.exe" core graphs list --user-config "$root/config"
    if ($LASTEXITCODE -ne 1 -or @(Get-Process evorch-core -ErrorAction SilentlyContinue | Where-Object Path -EQ "$bin\evorch-core.exe").Count) {
        throw 'Recovery CLI unexpectedly launched Core'
    }
    foreach ($iteration in 1..2) {
        $start = [Diagnostics.ProcessStartInfo]::new("$bin/evorch.exe")
        $start.WorkingDirectory = $project.FullName
        $start.UseShellExecute = $false
        $start.RedirectStandardOutput = $true
        $start.RedirectStandardError = $true
        foreach ($arg in 'reindex-threads', '--user-config', "$root/config", '--wait') {
            $start.ArgumentList.Add($arg)
        }
        $client = [Diagnostics.Process]::Start($start)
        $stdout = $client.StandardOutput.ReadToEndAsync()
        $stderr = $client.StandardError.ReadToEndAsync()
        if (!$client.WaitForExit(45000)) {
            $client.Kill()
            throw 'CLI did not exit before the Core idle deadline'
        }
        if (!$stdout.Wait(5000) -or !$stderr.Wait(5000)) {
            throw 'A child retained the CLI output pipes after client exit'
        }
        Write-Host $stdout.Result $stderr.Result
        if ($client.ExitCode) {
            # Resident Core has no handle into a client console. Repeat the
            # startup in the foreground to surface any bootstrap diagnostic.
            $diagnostic = Start-Process -FilePath "$bin/evorch-core.exe" -PassThru -NoNewWindow `
                -WorkingDirectory $project.FullName -ArgumentList '--config-dir', ('"' + $root + '\config"')
            if (!$diagnostic.WaitForExit(20000)) { $diagnostic.Kill() }
            throw "Core reindex attempt $iteration failed"
        }
        if (($stdout.Result | ConvertFrom-Json).status -ne 'completed') {
            throw 'Reindex did not complete'
        }
        $cores = @(Get-Process evorch-core | Where-Object Path -EQ "$bin\evorch-core.exe")
        if ($cores.Count -ne 1) { throw 'Expected a single resident Core' }
        if ($iteration -eq 1) { $first = $cores[0].Id }
        elseif ($cores[0].Id -ne $first) { throw 'The second client did not reuse Core' }
    }

    & "$bin/evorch.exe" core stop --yes --user-config "$root/config"
    if ($LASTEXITCODE -ne 1 -or !(Get-Process -Id $first -ErrorAction SilentlyContinue)) {
        throw 'Unsupported clean stop must be refused without changing Core'
    }

    foreach ($group in 'graphs', 'quarantine') {
        & "$bin/evorch.exe" core $group list --user-config "$root/config"
        if ($LASTEXITCODE) { throw "Recovery query failed for $group" }
    }

    # Exercise the actual eframe entry point and wait for its first visible
    # window, including on runners with the Microsoft software DX12 adapter.
    $title = "evorch-smoke-" + [guid]::NewGuid()
    $gui = Start-Process -FilePath "$bin/evorch-gui.exe" -PassThru -NoNewWindow `
        -WorkingDirectory $project.FullName -ArgumentList '--config-dir', ('"' + $root + '\config"'), '--window-title', $title
    try {
        $limit = [Diagnostics.Stopwatch]::StartNew()
        do {
            if ($gui.WaitForExit(250)) { throw "GUI exited before showing a window ($($gui.ExitCode))" }
            $gui.Refresh()
            if ($limit.Elapsed.TotalSeconds -gt 45) { throw 'No visible workbench window' }
        } until ($gui.MainWindowHandle -ne 0 -and $gui.MainWindowTitle -eq $title)
        # WM_CLOSE prompts the user. Test a lost client without selecting a
        # shutdown action, then verify that the same Core survives the loss.
        if ($gui.WaitForExit(1500) -or !$gui.Responding) { throw 'Workbench window is not responding' }
        Write-Host "Workbench window is visible and responding"
    } finally {
        if (!$gui.HasExited) { $gui.Kill() }
        if (!$gui.WaitForExit(10000)) { throw 'GUI process did not terminate' }
    }
    if ($cores[0].HasExited) { throw 'Losing the GUI stopped the shared Core' }
} finally {
    Pop-Location
    Get-Process evorch-core -ErrorAction SilentlyContinue | Where-Object Path -EQ "$bin\evorch-core.exe" | Stop-Process -Force
}

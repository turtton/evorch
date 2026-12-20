# Exercise the installed layout without accessing the runner's real projects or models.
param([Parameter(Mandatory)][string]$BuildDir, [switch]$VerifyDatabase)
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
    $description = & "$bin/evorch-core.exe" --describe-handoff | ConvertFrom-Json
    $identity = "sha256:" + (Get-FileHash "$bin/evorch-core.exe").Hash.ToLowerInvariant()
    if ($LASTEXITCODE -or $description.build_identity -ne $identity -or
        $description.platform -ne 'windows-x86_64' -or !$description.tool_catalog -or
        $description.protocol -lt 1 -or (Test-Path "$root/config/evorch-events.db")) {
        throw 'Incorrect read-only Windows Core self-description'
    }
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

    & "$bin/evorch.exe" core restart status --user-config "$root/config"
    if ($LASTEXITCODE -ne 1 -or $cores[0].HasExited) {
        throw 'Unsupported planned restart must be refused without changing Core'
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

    # The stop client must observe the terminal seal, not just an accepted
    # request. A fresh cold launch then consumes that exact durable seal.
    foreach ($generation in 1..2) {
        # Keep a process handle open so .NET can read the exit code even
        # when a detached Core exits before the stop client returns.
        $null = $cores[0].Handle
        $response = & "$bin/evorch.exe" core stop --yes --user-config "$root/config"
        Write-Host ($response -join "`n")
        if ($LASTEXITCODE -or !($response -match '^Seal confirmed ')) {
            # Only the isolated smoke-test Core's shutdown diagnostics. A
            # public terminal deliberately omits the owner's internal error.
            $null = $cores[0].WaitForExit(15000)
            $log = "$env:LOCALAPPDATA/evorch/logs/core-$($cores[0].Id).log"
            if (Test-Path -LiteralPath $log) {
                Get-Content -LiteralPath $log -Tail 80 |
                    Select-String 'clean_stop|clean stop exited|clean stop sealed' |
                    ForEach-Object { Write-Host $_.Line }
            }
            if ($VerifyDatabase) {
                @'
import pathlib, sqlite3, sys
with sqlite3.connect(pathlib.Path(sys.argv[1]).resolve().as_uri() + "?mode=ro", uri=True) as db:
    print("Stop diagnostic", db.execute(
        "SELECT phase, revision, failure_reason FROM restart_transactions WHERE purpose = 'clean_stop'"
    ).fetchall())
'@ | python -I - "$root/config/evorch-events.db"
            }
            throw "Core did not confirm the seal for generation $generation"
        }
        if (!$cores[0].WaitForExit(15000)) { throw 'Sealed Core did not exit' }
        if ($cores[0].ExitCode -ne 0) {
            throw "Sealed Core exited with code $($cores[0].ExitCode)"
        }
        if ($generation -eq 1) {
            & "$bin/evorch.exe" reindex-threads --user-config "$root/config" --wait
            if ($LASTEXITCODE) { throw 'Cold activation after clean stop failed' }
            $cores = @(Get-Process evorch-core | Where-Object Path -EQ "$bin\evorch-core.exe")
            if ($cores.Count -ne 1 -or $cores[0].HasExited) { throw 'Expected a new active Core' }
        }
    }
    if ($VerifyDatabase) {
        # Both processes have exited. Read an isolated CI database without
        # sharing any connection with the product writer.
        @'
import pathlib, sqlite3, sys
db = pathlib.Path(sys.argv[1]).resolve()
with sqlite3.connect(db.as_uri() + "?mode=ro", uri=True) as connection:
    rows = connection.execute("""
        SELECT phase, old_epoch, adopted_epoch, old_build, adopted_build
        FROM restart_transactions WHERE purpose = 'clean_stop' ORDER BY rowid
    """).fetchall()
assert len(rows) == 2, rows
first, second = rows
assert first[0] in ("adopted", "completed") and second[0] == "sealed", rows
assert first[1] != first[2] and first[2] == second[1], rows
assert first[3] == first[4] == second[3] == sys.argv[2], rows
print("Cold boot adopted the first seal under a fresh epoch")
'@ | python -I - "$root/config/evorch-events.db" $identity
        if ($LASTEXITCODE) { throw 'Clean stop storage verification failed' }
    }
} finally {
    Pop-Location
    Get-Process evorch-core -ErrorAction SilentlyContinue | Where-Object Path -EQ "$bin\evorch-core.exe" | Stop-Process -Force
}

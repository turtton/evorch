# Exercise the installed layout without accessing the runner's real projects or models.
param([Parameter(Mandatory)][string]$BuildDir, [switch]$VerifyDatabase, [switch]$TestHandoff, [switch]$TestWeb)
$ErrorActionPreference = 'Stop'
$root = Join-Path $env:LOCALAPPDATA ("evorch-test-" + [guid]::NewGuid())
$bin = New-Item -ItemType Directory -Path "$root/bin" -Force
$project = New-Item -ItemType Directory -Path "$root/テスト project"
$products = @('evorch', 'evorch-core', 'evorch-gui', 'evorch-offline', 'evorch-js-worker', 'evorch-git-worker')
if ($TestHandoff) {
    $selector = New-Item -ItemType Directory -Path "$root/選択 editor"
    $resolver = Join-Path $selector.FullName 'select build.exe'
    Copy-Item "$BuildDir/windows-resolver-fixture.exe" $resolver
    # The private installation copy would hide hard links in local builds.
    & $resolver check-images (Get-Item -LiteralPath $BuildDir).FullName @products
    if ($LASTEXITCODE) { throw 'Cargo outputs cannot be used for a native handoff' }
}
foreach ($name in $products) {
    Copy-Item "$BuildDir/$name.exe" $bin
}
Copy-Item -LiteralPath "$BuildDir/search" -Destination $bin -Recurse
$nextBin = New-Item -ItemType Directory -Path "$root/次の Core"
Copy-Item "$bin/*.exe" $nextBin
Copy-Item -LiteralPath "$bin/search" -Destination $nextBin -Recurse
$currentCore = "$bin\evorch-core.exe"
$nextCore = "$nextBin\evorch-core.exe"
$installations = [ordered]@{current = $currentCore; alternate = $nextCore}
if ($TestHandoff) {
    $driver = "$bin/e2e-update-gui.exe"
    Copy-Item "$BuildDir/e2e-update-gui.exe" $driver
    $upgradeBin = New-Item -ItemType Directory -Path "$root/別のビルド"
    Copy-Item "$bin/*.exe" $upgradeBin
    Copy-Item -LiteralPath "$bin/search" -Destination $upgradeBin -Recurse
    $upgradeCore = "$upgradeBin\evorch-core.exe"
    Copy-Item "$BuildDir/windows-handoff-test-core.exe" $upgradeCore -Force
    $installations.Add('resolved', $currentCore)
    $installations.Add('upgrade', $upgradeCore)
}
$env:LOCALAPPDATA = "$root/data"
$env:RUST_BACKTRACE = '1'
$env:EVORCH_RESOLVER_SENTINEL = 'must not reach a resolver'
# The regular GUI logs a session-open event only after a successful handshake.
# Observe that evidence in the same GUI process before and after the handoff.
function Wait-WorkbenchSession([Diagnostics.Process]$Process, [decimal]$PreviousEpoch = 0) {
    $log = "$env:LOCALAPPDATA/evorch/logs/gui-$($Process.Id).log"
    $limit = [Diagnostics.Stopwatch]::StartNew()
    $opened = $null
    do {
        if ($Process.WaitForExit(250)) { throw 'Workbench exited while connecting' }
        if ($limit.Elapsed.TotalSeconds -gt 45) {
            if (Test-Path -LiteralPath $log) {
                Get-Content -LiteralPath $log -Tail 10 | ForEach-Object { Write-Host $_ }
            }
            throw "Missing workbench connection evidence after epoch $PreviousEpoch"
        }
        if (!(Test-Path -LiteralPath $log)) { continue }
        $previousSeen = $PreviousEpoch -eq 0
        $planned = $previousSeen
        foreach ($line in Get-Content -LiteralPath $log) {
            if ($previousSeen -and $line -match 'planned_restart=true\b') { $planned = $true }
            if ($line -match 'session-open.*\bcore_epoch=([0-9]+)\b') {
                $epoch = [decimal]$Matches[1]
                if ($epoch -eq $PreviousEpoch) { $previousSeen = $true }
                if ($planned -and $epoch -gt 0 -and ($PreviousEpoch -eq 0 -or $epoch -eq ($PreviousEpoch + 1))) {
                    $opened = $epoch
                    break
                }
            }
        }
    } until ($null -ne $opened)
    $Process.Refresh()
    if (!$Process.Responding -or $Process.MainWindowTitle -ne $title) {
        throw 'Workbench window is not responding'
    }
    return $opened
}
Push-Location $project
try {
    & "$bin/evorch-gui.exe" --help
    if ($LASTEXITCODE) { throw 'GUI argument parsing failed' }
    # Resolution is diagnostic only, even if the optional bundle is missing.
    $probe = Join-Path $root 'unused configuration'
    $originalHelper = $env:EVORCH_RENDERER_EXEC
    try {
        Remove-Item Env:EVORCH_RENDERER_EXEC -ErrorAction SilentlyContinue
        $helper = & $currentCore --config-dir $probe --print-renderer-helper
        if ($LASTEXITCODE -or !$helper -or $helper.Replace('\\?\', '') -ne "$bin\renderer\evorch-renderer.exe") {
            throw 'Core did not select its installed renderer bundle'
        }
        $env:EVORCH_RENDERER_EXEC = "$nextBin\custom renderer.exe"
        $helper = & $currentCore --config-dir $probe --print-renderer-helper
        if ($LASTEXITCODE -or $helper -cne $env:EVORCH_RENDERER_EXEC) {
            throw 'Core did not preserve an absolute renderer override'
        }
        $env:EVORCH_RENDERER_EXEC = '.\renderer.exe'
        $reason = & $currentCore --config-dir $probe --print-renderer-helper 2>&1
        if (!$LASTEXITCODE -or ($reason -join ' ') -notmatch 'EVORCH_RENDERER_EXEC must be') {
            throw 'Core did not reject a relative renderer override'
        }
        if (Test-Path -LiteralPath $probe) { throw 'Renderer diagnostics touched Core state' }
    } finally {
        $env:EVORCH_RENDERER_EXEC = $originalHelper
    }
    $description = & "$bin/evorch-core.exe" --describe-handoff | ConvertFrom-Json
    $identity = "sha256:" + (Get-FileHash "$bin/evorch-core.exe").Hash.ToLowerInvariant()
    if ($LASTEXITCODE -or $description.version -ne 3 -or $description.build_identity -ne $identity -or
        $description.platform -ne 'windows-x86_64' -or !$description.tool_catalog -or
        $description.protocol -lt 1 -or (Test-Path "$root/config/evorch-events.db")) {
        throw 'Incorrect read-only Windows Core self-description'
    }
    $lastIdentity = $identity
    if ($TestHandoff) {
        & $resolver check
        if ($LASTEXITCODE) { throw 'Native resolver controls failed' }
        $timer = [Diagnostics.Stopwatch]::StartNew()
        & $resolver federation $root
        if ($LASTEXITCODE) { throw 'Native federation relay checks failed' }
        Write-Host "Local federation and rotation passed in $($timer.ElapsedMilliseconds) ms"
        $other = & $upgradeCore --describe-handoff | ConvertFrom-Json
        $lastIdentity = "sha256:" + (Get-FileHash $upgradeCore).Hash.ToLowerInvariant()
        if ($LASTEXITCODE -or $other.version -ne 3 -or $other.build_identity -ne $lastIdentity -or
            $lastIdentity -eq $identity -or $other.tool_catalog -ne $description.tool_catalog) {
            throw 'Expected a separately linked Core with identical tool schemas'
        }
    }
    if ($TestWeb) {
        & "$PSScriptRoot/web-smoke.ps1" -Bin $bin.FullName -Root $root -Dist $env:EVORCH_WEB_DIST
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

    if ($TestHandoff) {
        $resolvePair = ConvertTo-Json -InputObject @($resolver, 'bundle', $upgradeBin.FullName) -Compress
        $outLink = ConvertTo-Json -InputObject @($resolver, 'bundle', $upgradeBin.FullName, '{out_link}') -Compress
        $entries = @"
[core.restart.targets.bundle]
argv = $resolvePair
gui_suffix = 'evorch-gui.exe'
core_suffix = 'evorch-core.exe'
resolve_timeout_secs = 20

[core.restart.targets.links]
argv = $outLink
gui_suffix = 'evorch-gui.exe'
core_suffix = 'evorch-core.exe'
resolve_timeout_secs = 20
"@
        Add-Content -LiteralPath "$root/config/config.toml" -Encoding utf8NoBOM -Value ("`n" + $entries + "`n")
        & $resolver prepare $root $upgradeBin.FullName $first
        if ($LASTEXITCODE -or $cores[0].HasExited) { throw 'Update preparation failed or stopped Core' }
        $builds = @(Get-Content -LiteralPath "$selector/select build.builds")
        if ($builds.Count -ne 1 -or $builds[0] -ne 'built') { throw 'An unauthorized update resolver ran' }
    }

    foreach ($query in 'status', 'targets') {
        & "$bin/evorch.exe" core restart $query --user-config "$root/config"
        if ($LASTEXITCODE) { throw "Restart query failed for $query" }
    }
    & "$bin/evorch.exe" core restart request --target unknown --yes --user-config "$root/config"
    if (!$LASTEXITCODE -or $cores[0].HasExited) {
        throw 'Unknown target must be refused without changing Core'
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
        $initialEpoch = Wait-WorkbenchSession $gui
        Write-Host "Workbench window is visible, responding and connected"
        $previousEpoch = $initialEpoch
        foreach ($target in $installations.Keys) {
            $expected = $installations[$target]
            if ($target -eq 'resolved') {
                $literal = '日本語 & %PATH% ! "quoted" \'
                $arguments = ConvertTo-Json -InputObject @($resolver, 'choose', $literal, '', $root) -Compress
                $entry = @"
[core.restart.targets.resolved]
argv = $arguments
result_suffix = 'bin/evorch-core.exe'
resolve_timeout_secs = 20
"@
                Add-Content -LiteralPath "$root/config/config.toml" -Encoding utf8NoBOM -Value ("`n" + $entry + "`n")
                $list = & "$bin/evorch.exe" core restart targets --user-config "$root/config"
                if ($LASTEXITCODE -or !(($list -join ' ') -match 'resolved') -or (Test-Path "$selector/select build.calls")) {
                    throw 'Listing the catalog must discover the resolver without running it'
                }
            } elseif ($target -ne 'current') {
                # Change the local catalog while Core and the original GUI run.
                $quoted = ConvertTo-Json -InputObject $expected -Compress
                Add-Content -LiteralPath "$root/config/config.toml" -Encoding utf8NoBOM -Value "`n[core.restart.targets.$target]`npath = $quoted"
            }
            $previous = $cores[0]
            $null = $previous.Handle
            $duration = [Diagnostics.Stopwatch]::StartNew()
            & "$bin/evorch.exe" core restart request --target $target --yes --user-config "$root/config"
            if ($LASTEXITCODE -or !$previous.WaitForExit(10000) -or $previous.ExitCode -ne 0) {
                Get-ChildItem -Path "$env:LOCALAPPDATA/evorch/logs/core-*.log" -ErrorAction SilentlyContinue |
                    ForEach-Object { Get-Content -LiteralPath $_.FullName -Tail 80 } |
                    Select-String 'restart_diagnostic|planned exit|planned boot' |
                    ForEach-Object { Write-Host $_.Line }
                if ($VerifyDatabase) {
                    @'
import pathlib, sqlite3, sys
with sqlite3.connect(pathlib.Path(sys.argv[1]).resolve().as_uri() + "?mode=ro", uri=True) as db:
    print("Restart diagnostic", db.execute(
            "SELECT phase, revision, failure_reason, ready_at_ms FROM restart_transactions WHERE purpose = 'planned_exec'"
    ).fetchall())
'@ | python -I - "$root/config/evorch-events.db"
                }
                throw "Restart and CLI reconnection failed for $target"
            }
            $cores = @(Get-Process evorch-core | Where-Object { $_.Path -in $installations.Values })
            if ($cores.Count -eq 1 -and $cores[0].Path -ne $expected) {
                throw "Successor used an unexpected installation for $target"
            }
            if ($cores.Count -ne 1 -or $cores[0].Id -eq $previous.Id) {
                throw 'Expected exactly one successor Core'
            }
            $successorEpoch = Wait-WorkbenchSession $gui $previousEpoch
            $previousEpoch = $successorEpoch
            & "$bin/evorch.exe" core restart status --user-config "$root/config"
            if ($LASTEXITCODE) { throw 'Successor rejected restart status query' }
            Write-Host "Workbench reconnected across $target Core handoff $($previous.Id) -> $($cores[0].Id) in $($duration.ElapsedMilliseconds) ms"
        }
        if ($TestHandoff) {
            $invocations = @(Get-Content -LiteralPath "$selector/select build.calls")
            if ($invocations.Count -ne 1 -or $invocations[0] -ne 'called') {
                throw 'Reprobe must not run the resolver again'
            }
        }
        # WM_CLOSE prompts the user. Test a lost client without selecting a
        # shutdown action, then verify that the same Core survives the loss.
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
    restarts = connection.execute("""
        SELECT phase, old_epoch, successor_epoch, adopted_epoch, old_build, successor_build,
               adopted_build, target_identity, ready_at_ms
        FROM restart_transactions WHERE purpose = 'planned_exec' ORDER BY rowid
    """).fetchall()
assert len(rows) == 2, rows
first, second = rows
assert first[0] in ("adopted", "completed") and second[0] == "sealed", rows
assert first[1] != first[2] and first[2] == second[1], rows
initial, last = sys.argv[2], sys.argv[5]
assert first[3] == last and first[4] == second[3] == initial, rows
targets = [("current", initial), ("alternate", initial)]
if last != initial:
    targets.extend([("resolved", initial), ("upgrade", last)])
assert len(restarts) == len(targets), restarts
epoch = int(sys.argv[3])
build = initial
for restart, (target, successor) in zip(restarts, targets):
    assert restart[0] in ("adopted", "completed") and restart[8] is not None, restart
    assert restart[1] == epoch and epoch + 1 == restart[2] == restart[3], restart
    assert restart[4] == build and restart[5] == restart[6] == successor and restart[7] == target, restart
    epoch, build = restart[3], successor
assert epoch == int(sys.argv[4]) == first[1], (restarts, rows)
print("All planned restarts adopted the expected build and epoch and reached Ready")
print("Cold boot adopted the first seal under a fresh epoch")
'@ | python -I - "$root/config/evorch-events.db" $identity $initialEpoch $successorEpoch $lastIdentity
        if ($LASTEXITCODE) { throw 'Clean stop storage verification failed' }
    }
    if ($TestHandoff) {
        foreach ($retry in $false, $true) {
            & "$PSScriptRoot/update-smoke.ps1" -ConfigDir "$root/update-$retry" `
                -Driver $driver -Bin $bin.FullName -Upgrade $upgradeBin.FullName -Resolver $resolver `
                -InitialBuild $identity -NextBuild $lastIdentity -Retry:$retry -VerifyDatabase:$VerifyDatabase
        }
    }
} finally {
    Pop-Location
    Get-Process evorch-core -ErrorAction SilentlyContinue | Where-Object { $_.Path -in $installations.Values } | Stop-Process -Force
}

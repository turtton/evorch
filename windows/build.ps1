#Requires -Version 7.0
# Build the two workers first. Hash the actual executables after signing, if any.
param([switch]$Release, [switch]$TestWorker, [switch]$TestHandoff, [switch]$TestRecovery, [switch]$BuildWorkbenchTests,
      [ValidateNotNullOrEmpty()][string]$PackageDirectory)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/build-images.ps1"
. "$PSScriptRoot/package.ps1"
if ($PackageDirectory -and !$TestWorker) { throw 'Packaging requires the installed worker tests' }
$flags = @('--locked', '--target-dir', 'target')
$profileName = 'debug'
if ($Release) { $flags += '--release'; $profileName = 'release' }
$guest = 'target/wasm32-wasip1/release/evorch-js-worker.wasm'
if (!(Test-Path $guest -PathType Leaf)) { throw "Build the WASI guest first ($guest)" }
$env:EVORCH_JS_GUEST_WASM = (Resolve-Path $guest).Path
& "$PSScriptRoot/install-search.ps1" -ProfileName $profileName
# A previous build in the same PowerShell must not affect the worker image.
$env:EVORCH_WINDOWS_GIT_SHA256 = $null
$buildDir = "target/$profileName"
$workers = @('evorch-js-worker', 'evorch-git-worker')
$desktop = @('evorch', 'evorch-gui', 'evorch-core', 'evorch-offline')
$messages = cargo build @flags --message-format=json-render-diagnostics -p evorch-js-worker --bin evorch-js-worker -p windows-security --features windows-security/diff-worker --bin evorch-git-worker
if ($LASTEXITCODE) { throw 'Worker build failed' }
Publish-EvorchImages -BuildDir $buildDir -Names $workers -Messages $messages
$worker = "$buildDir/evorch-js-worker.exe"
$gitWorker = "$buildDir/evorch-git-worker.exe"
$env:EVORCH_WINDOWS_JS_SHA256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $worker).Hash
$env:EVORCH_WINDOWS_GIT_SHA256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $gitWorker).Hash
# Link the second Core in the same build graph. No extra dependency build.
$handoff = @()
$fixtures = @()
if ($TestHandoff) {
    $fixtures = @('e2e-update-gui', 'windows-handoff-test-core', 'windows-resolver-fixture')
    $handoff = @('-p', 'core-client-e2e', '--bin', 'e2e-update-gui', '--features', 'evorch-core/windows-handoff-test', '--bin', 'windows-handoff-test-core', '--bin', 'windows-resolver-fixture')
}
$messages = cargo build @flags @handoff --message-format=json-render-diagnostics -p evorch -p gui -p evorch-core -p evorch-offline --bin evorch --bin evorch-gui --bin evorch-core --bin evorch-offline
if ($LASTEXITCODE) { throw 'Desktop build failed' }
Publish-EvorchImages -BuildDir $buildDir -Names $desktop -Fixtures $fixtures -Messages $messages
if ($TestWorker -or $TestRecovery -or $BuildWorkbenchTests) {
    $targets = @()
    if ($TestWorker) { $targets += @('-p', 'tools', '--test', 'windows_js') }
    if ($TestRecovery) { $targets += @('-p', 'storage', '--test', 'quarantine_admin') }
    # Build the workbench library in the same graph to reuse more
    # dependencies across the installed and library test suites.
    if ($BuildWorkbenchTests) { $targets += @('-p', 'gui', '--lib') }
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $artifacts = cargo test @flags @targets --no-run --message-format=json-render-diagnostics
    $integrationExit = $LASTEXITCODE
    Write-Host "Native test build took $($timer.ElapsedMilliseconds) ms"
}
# Check the final images after Cargo has finished. Keep the smoke test
# available if only the separate integration test build failed.
Assert-EvorchImages -BuildDir $buildDir -Names ($workers + $desktop)
if ($env:GITHUB_ACTIONS -eq 'true' -and $env:GITHUB_OUTPUT) {
    Add-Content -LiteralPath $env:GITHUB_OUTPUT -Value 'desktop_ready=true' -Encoding utf8
}
if ($TestWorker -or $TestRecovery -or $BuildWorkbenchTests) {
    if ($integrationExit) { throw 'Native integration test build failed' }
    # Use the same private installation layout as smoke.ps1. Hosted runners
    # may grant other users write access to the checkout drive.
    $harnesses = @($artifacts | ForEach-Object { $_ | ConvertFrom-Json } |
        Where-Object { $_.executable -and $_.profile.test })
    if ($BuildWorkbenchTests) {
        $gui = Get-EvorchLibraryTest $harnesses $buildDir gui
        Write-Host "Workbench test image $gui"
        if ($env:GITHUB_ACTIONS -eq 'true' -and $env:GITHUB_OUTPUT) {
            Add-Content -LiteralPath $env:GITHUB_OUTPUT -Value "workbench_test=$gui" -Encoding utf8
        }
    }
    $tests = @($harnesses | Where-Object { $_.target.kind -contains 'test' })
    $install = New-Item -ItemType Directory -Path (Join-Path $env:LOCALAPPDATA "evorch-js-$([guid]::NewGuid())")
    $previousDesktop = $env:EVORCH_TEST_DESKTOP
    $previousWorker = $env:EVORCH_TEST_JS_REQUIRED
    $failures = @()
    try {
        Copy-Item -Path $worker, $gitWorker -Destination $install.FullName
        Copy-Item -LiteralPath "target/$profileName/search" -Destination $install.FullName -Recurse
        if ($TestWorker) {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            try {
                $test = @($tests | Where-Object { $_.target.name -eq 'windows_js' })
                if ($test.Count -ne 1) { throw 'Expected one Windows JS test binary' }
                $harness = Join-Path $install.FullName 'windows_js.exe'
                Copy-Item $test[0].executable $harness
                & "$PSScriptRoot/install-shell-tool.ps1" -Installation $install.FullName -Name local-rg -Program (Join-Path $install.FullName 'search\rg.exe')
                # Keep each preparation failure fatal, but still run the other
                # installed tools and report their independent results.
                $toolIdentities = @{}
                # Download each distribution once. Preserve the identity of
                # every individual executable and its manifest across testing.
                $images = Get-EvorchCoreutils
                foreach ($group in 'lua', 'coreutils') {
                    try {
                        & "$PSHOME/pwsh.exe" -NoProfile -NonInteractive -File "$PSScriptRoot/qualify-$group.ps1" -Installation $install.FullName
                        if ($LASTEXITCODE) { throw "Could not prepare the $group fixture" }
                        $aliases = if ($group -eq 'lua') { 'lua' } else { $images.Keys }
                        foreach ($tool in $aliases) {
                            $identity = Get-EvorchToolIdentity $install.FullName $tool
                            if ($group -eq 'coreutils' -and !$identity.StartsWith($images[$tool].Sha256, [StringComparison]::Ordinal)) {
                                throw "Unexpected installed $tool image"
                            }
                            $toolIdentities[$tool] = $identity
                        }
                    } catch {
                        $failures += $_.Exception.Message
                        Write-Warning $_.Exception.Message
                    }
                }
                $env:EVORCH_TEST_JS_REQUIRED = "1"
                $suite = & $harness --list
                if ($LASTEXITCODE -or !($suite -match 'git::packaged_worker_reports_unstaged_changes: test') -or
                    !($suite -match 'search::packaged_search_uses_only_the_verified_images: test') -or
                    !($suite -match 'coreutils::packaged_coreutils_process_files_and_stdin_in_isolation: test') -or
                    !($suite -match 'lua::standalone_lua_reads_a_project_script_and_piped_data_in_isolation: test') -or
                    !($suite -match 'verified_worker_runs_without_host_capabilities_and_reaps_on_drop: test')) {
                    throw 'A packaged worker test is missing'
                }
                & $harness --nocapture
                if ($LASTEXITCODE) { throw 'Windows worker tests failed' }
            } catch {
                $failures += $_.Exception.Message
                Write-Warning $_.Exception.Message
            } finally {
                Write-Host "Worker tests took $($timer.ElapsedMilliseconds) ms"
            }
        }
        if ($TestRecovery) {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            try {
                $test = @($tests | Where-Object { $_.target.name -eq 'quarantine_admin' })
                if ($test.Count -ne 1) { throw 'Expected one recovery test binary' }
                foreach ($name in 'evorch', 'evorch-core', 'evorch-gui', 'evorch-offline') {
                    Copy-Item "target/$profileName/$name.exe" $install.FullName
                }
                $env:EVORCH_TEST_DESKTOP = $install.FullName
                $recovery = $test[0].executable
                $suite = & $recovery --ignored --list
                if ($LASTEXITCODE -or !($suite -match 'packaged_agent_reads_the_project_and_reuses_the_prompt_prefix: test') -or
                    !($suite -match 'packaged_worker_edits_source_and_verifies_the_git_patch: test') -or
                    !($suite -match 'packaged_core_replays_a_captured_thread_and_verifies_both_arms: test')) {
                    throw 'The packaged agent integration test is missing'
                }
                & $recovery --include-ignored --nocapture
                if ($LASTEXITCODE) { throw 'Windows desktop and recovery tests failed' }
            } catch {
                $failures += $_.Exception.Message
                Write-Warning $_.Exception.Message
            } finally {
                Write-Host "Recovery tests took $($timer.ElapsedMilliseconds) ms"
            }
        }
        # --lib also built these two suites. Check the native storage
        # boundary and the shared JavaScript result conversion with them.
        if ($BuildWorkbenchTests) {
            $cases = [ordered]@{}
            if ($TestRecovery) {
                $cases.storage = @(
                    'inspect::open::tests::inspecting_leaves_the_locks_other_connections_hold_in_this_process_alone',
                    'inspect::open::tests::inspection_shares_the_lease_with_writers_and_yields_to_maintenance',
                    'maintenance::cleanup_archive_blockers::tests::backups_are_never_overwritten_or_aliased'
                )
            }
            if ($TestWorker) {
                $cases.tools = @(
                    'tools::run_js::normalize::tests::',
                    'tools::run_js::description::tests::'
                )
            }
            foreach ($package in $cases.Keys) {
                try {
                    $suite = Get-EvorchLibraryTest $harnesses $buildDir $package
                    Invoke-EvorchLibraryTest $suite $package $cases[$package] | Tee-Object -Variable results
                    foreach ($case in $cases[$package]) {
                        if (!($results -match "^test $case.* \.\.\. ok$")) { throw "No passing case for $case" }
                    }
                } catch {
                    $failures += $_.Exception.Message
                    Write-Warning $_.Exception.Message
                }
            }
        }
        if ($PackageDirectory -and !$failures.Count) {
            Export-EvorchDesktop -PackageDirectory $PackageDirectory -ProfileName $profileName -Names ($workers + $desktop) `
                -Installation $install.FullName -ToolIdentities $toolIdentities
        }
    } finally {
        $env:EVORCH_TEST_DESKTOP = $previousDesktop
        $env:EVORCH_TEST_JS_REQUIRED = $previousWorker
        Remove-Item -LiteralPath $install.FullName -Recurse -Force
    }
    if ($failures.Count) { throw ($failures -join [Environment]::NewLine) }
}

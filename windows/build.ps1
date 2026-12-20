#Requires -Version 7.0
# Build the interpreter first. Hash the actual executable after signing, if any.
param([switch]$Release, [switch]$TestWorker, [switch]$TestHandoff, [switch]$TestRecovery)
$ErrorActionPreference = 'Stop'
$flags = @('--locked')
$profileName = 'debug'
if ($Release) { $flags += '--release'; $profileName = 'release' }
$guest = 'target/wasm32-wasip1/release/evorch-js-worker.wasm'
if (!(Test-Path $guest -PathType Leaf)) { throw "Build the WASI guest first ($guest)" }
$env:EVORCH_JS_GUEST_WASM = (Resolve-Path $guest).Path
cargo build @flags -p evorch-js-worker --bin evorch-js-worker
if ($LASTEXITCODE) { throw 'Interpreter build failed' }
$worker = "target/$profileName/evorch-js-worker.exe"
# Cargo can hard-link the binary into deps. The production file identity
# check requires a single link, so replace only the top-level directory entry.
$destination = (Resolve-Path $worker).Path
$standalone = "$destination.$([guid]::NewGuid()).tmp"
[IO.File]::Copy($destination, $standalone)
[IO.File]::Move($standalone, $destination, $true)
$env:EVORCH_WINDOWS_JS_SHA256 = (Get-FileHash -Algorithm SHA256 $worker).Hash
# Link the second Core in the same build graph. No extra dependency build.
$handoff = @()
if ($TestHandoff) {
    $handoff = @('-p', 'core-client-e2e', '--bin', 'e2e-update-gui', '--features', 'evorch-core/windows-handoff-test', '--bin', 'windows-handoff-test-core', '--bin', 'windows-resolver-fixture')
}
cargo build @flags @handoff -p evorch -p gui -p evorch-core -p evorch-offline --bin evorch --bin evorch-gui --bin evorch-core --bin evorch-offline
if ($LASTEXITCODE) { throw 'Desktop build failed' }
if ($TestWorker -or $TestRecovery) {
    # Use the same private installation layout as smoke.ps1. Hosted runners
    # may grant other users write access to the checkout drive.
    $targets = @()
    if ($TestWorker) { $targets += @('-p', 'tools', '--test', 'windows_js') }
    if ($TestRecovery) { $targets += @('-p', 'storage', '--test', 'quarantine_admin') }
    $artifacts = cargo test @flags @targets --no-run --message-format=json-render-diagnostics
    if ($LASTEXITCODE) { throw 'Native integration test build failed' }
    $tests = @($artifacts | ForEach-Object { $_ | ConvertFrom-Json } |
        Where-Object { $_.executable -and $_.target.kind -contains 'test' })
    $install = New-Item -ItemType Directory -Path (Join-Path $env:LOCALAPPDATA "evorch-js-$([guid]::NewGuid())")
    $previousDesktop = $env:EVORCH_TEST_DESKTOP
    $previousWorker = $env:EVORCH_TEST_JS_REQUIRED
    try {
        Copy-Item $worker $install.FullName
        if ($TestWorker) {
            $test = @($tests | Where-Object { $_.target.name -eq 'windows_js' })
            if ($test.Count -ne 1) { throw 'Expected one Windows JS test binary' }
            $harness = Join-Path $install.FullName 'windows_js.exe'
            Copy-Item $test[0].executable $harness
            $env:EVORCH_TEST_JS_REQUIRED = "1"
            & $harness --nocapture
            if ($LASTEXITCODE) { throw 'Windows JS worker test failed' }
        }
        if ($TestRecovery) {
            $test = @($tests | Where-Object { $_.target.name -eq 'quarantine_admin' })
            if ($test.Count -ne 1) { throw 'Expected one recovery test binary' }
            foreach ($name in 'evorch', 'evorch-core', 'evorch-gui', 'evorch-offline') {
                Copy-Item "target/$profileName/$name.exe" $install.FullName
            }
            $env:EVORCH_TEST_DESKTOP = $install.FullName
            $timer = [Diagnostics.Stopwatch]::StartNew()
            $recovery = $test[0].executable
            $suite = & $recovery --ignored --list
            if ($LASTEXITCODE -or !($suite -match 'packaged_agent_reads_the_project_and_reuses_the_prompt_prefix: test')) {
                throw 'The packaged agent integration test is missing'
            }
            & $recovery --include-ignored --nocapture
            if ($LASTEXITCODE) { throw 'Windows desktop and recovery tests failed' }
            Write-Host "Packaged agent, recovery and storage scenarios passed in $($timer.ElapsedMilliseconds) ms"
        }
    } finally {
        $env:EVORCH_TEST_DESKTOP = $previousDesktop
        $env:EVORCH_TEST_JS_REQUIRED = $previousWorker
        Remove-Item -LiteralPath $install.FullName -Recurse -Force
    }
}

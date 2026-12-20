#Requires -Version 7.0
# Build the interpreter first. Hash the actual executable after signing, if any.
param([switch]$Release, [switch]$TestWorker, [switch]$TestHandoff)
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
if ($TestWorker) {
    # Use the same private installation layout as smoke.ps1. Hosted runners
    # may grant other users write access to the checkout drive.
    $artifacts = cargo test @flags -p tools --test windows_js --no-run --message-format=json-render-diagnostics
    if ($LASTEXITCODE) { throw 'Windows JS test build failed' }
    $test = @($artifacts | ForEach-Object { $_ | ConvertFrom-Json } |
        Where-Object { $_.target.name -eq 'windows_js' -and $_.executable })
    if ($test.Count -ne 1) { throw 'Expected one Windows JS test binary' }
    $install = New-Item -ItemType Directory -Path (Join-Path $env:LOCALAPPDATA "evorch-js-$([guid]::NewGuid())")
    $harness = Join-Path $install.FullName 'windows_js.exe'
    try {
        Copy-Item $test[0].executable $harness
        Copy-Item $worker $install.FullName
        $env:EVORCH_TEST_JS_REQUIRED = "1"
        & $harness --nocapture
        if ($LASTEXITCODE) { throw 'Windows JS worker test failed' }
    } finally {
        Remove-Item -LiteralPath $install.FullName -Recurse -Force
    }
}

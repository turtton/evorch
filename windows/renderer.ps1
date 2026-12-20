#Requires -Version 7.0
# Run in an x64 Visual Studio developer shell with Ninja and CMake.
param(
    [switch] $Release,
    [string] $Archive = (Join-Path $env:TEMP 'evorch-cef-154.0.34-win64.tar.bz2'),
    [string] $Destination = 'target/renderer-add-on'
)
$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath $Destination) { throw 'Choose a new renderer output directory' }
$profileName = 'debug'
$target = 'target/cef-build'
$flags = @('--locked', '--target-dir', $target)
if ($Release) { $flags += '--release'; $profileName = 'release' }
$oldCef = $env:CEF_PATH
$work = New-Item -ItemType Directory -Path (Join-Path $env:LOCALAPPDATA "evorch-renderer-$([guid]::NewGuid())")
try {
    $env:CEF_PATH = Join-Path $work.FullName 'dist'
    & "$PSScriptRoot/setup-cef.ps1" -Archive $Archive -Destination $env:CEF_PATH
    $timer = [Diagnostics.Stopwatch]::StartNew()
    cargo build @flags -p evorch-renderer --lib
    if ($LASTEXITCODE) { throw 'CEF renderer build failed' }
    $artifacts = cargo test @flags -p renderer-ipc --test windows_renderer --no-run --message-format=json-render-diagnostics
    if ($LASTEXITCODE) { throw 'Renderer smoke harness build failed' }
    $test = @($artifacts | ForEach-Object { $_ | ConvertFrom-Json } |
        Where-Object { $_.executable -and $_.target.name -eq 'windows_renderer' })
    if ($test.Count -ne 1) { throw 'Expected one Windows renderer harness' }
    Write-Host "Built Windows renderer and test in $($timer.ElapsedMilliseconds) ms"
    $package = Join-Path $work.FullName 'renderer'
    & "$PSScriptRoot/../crates/evorch-renderer/package-windows.ps1" -BuildDir "$target/$profileName" -CefDir $env:CEF_PATH -Destination $package
    $revision = git rev-parse HEAD
    if ($LASTEXITCODE) { throw 'Cannot identify renderer revision' }
    $dist = Get-Content -LiteralPath "$env:CEF_PATH/archive.json" -Raw | ConvertFrom-Json
    @{ revision = $revision; archive = $dist.name; profile = $profileName } |
        ConvertTo-Json | Set-Content -LiteralPath "$package/evorch-build.json" -Encoding utf8NoBOM

    # Test a separate copy. Never publish test files, profiles or CEF logs.
    $install = New-Item -ItemType Directory -Path (Join-Path $work.FullName 'test')
    Copy-Item -LiteralPath $package -Destination $install.FullName -Recurse
    $harness = Join-Path $install.FullName 'renderer_test.exe'
    Copy-Item -LiteralPath $test[0].executable -Destination $harness
    $log = Join-Path $work.FullName 'smoke.log'
    $child = Start-Process -FilePath $harness -ArgumentList '--ignored','--nocapture' -WorkingDirectory $install.FullName -NoNewWindow -PassThru -RedirectStandardOutput $log
    if (!$child.WaitForExit(180000)) {
        $child.Kill($true)
        throw 'Windows renderer test timed out'
    }
    $child.WaitForExit()
    $output = Get-Content -LiteralPath $log -Raw
    Write-Host $output
    if ($child.ExitCode -ne 0 -or !$output -or !$output.Contains('test result: ok. 1 passed')) {
        throw 'Native offline rendering or cleanup failed'
    }
    $out = New-Item -ItemType Directory -Path $Destination
    Copy-Item -LiteralPath $package -Destination $out.FullName -Recurse
    foreach ($name in 'LICENSE-APACHE', 'LICENSE-MIT', 'NOTICE', 'THIRD_PARTY_NOTICES.md') {
        Copy-Item -LiteralPath $name -Destination $out.FullName
    }
} finally {
    $env:CEF_PATH = $oldCef
    Remove-Item -LiteralPath $work.FullName -Recurse -Force
}

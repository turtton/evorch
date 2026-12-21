#Requires -Version 7.0
# Inert images only. Exercise the same publisher as the real desktop build.
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/build-images.ps1"
$dir = New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) "evorch build-$([guid]::NewGuid())")
$previous = $env:EVORCH_WINDOWS_JS_SHA256
function Confirm-Refusal([scriptblock] $Action, [string] $Expected) {
    try { & $Action } catch {
        if ($_.Exception.Message -notmatch $Expected) { throw }
        return
    }
    throw "Unexpected success for $Expected"
}
function New-Artifact([string] $Name, [string] $Path) {
    ConvertTo-Json -Compress -InputObject @{
        reason = 'compiler-artifact'
        target = @{ name = $Name; kind = @('bin') }
        profile = @{ test = $false }
        fresh = $true
        executable = $Path
    }
}
try {
    $dep = Join-Path $dir.FullName 'dependency.exe'
    $image = Join-Path $dir.FullName 'evorch-js-worker.exe'
    $driver = Join-Path $dir.FullName 'driver.exe'
    [IO.File]::WriteAllText($dep, 'original')
    [IO.File]::WriteAllText($driver, 'fixture')
    New-Item -ItemType HardLink -Path $image -Target $dep | Out-Null
    $env:EVORCH_WINDOWS_JS_SHA256 = (Get-FileHash -LiteralPath $dep).Hash
    $product = @{ BuildDir = $dir.FullName; Names = @('evorch-js-worker') }
    $worker = New-Artifact evorch-js-worker $image
    $fixture = New-Artifact driver $driver
    $messages = @($worker, $fixture)
    Confirm-Refusal { Assert-EvorchImages @product } 'standalone'
    Confirm-Refusal { Publish-EvorchImages @product -Fixtures driver -Messages $worker } 'one Cargo binary'
    Confirm-Refusal { Publish-EvorchImages @product -Messages @($worker, $worker) } 'one Cargo binary'
    $stale = New-Artifact driver $dep
    Confirm-Refusal { Publish-EvorchImages @product -Fixtures driver -Messages @($worker, $stale) } 'one Cargo binary'
    Confirm-Refusal { Assert-EvorchImages @product } 'standalone'
    foreach ($pass in 1, 2) {
        Publish-EvorchImages @product -Fixtures driver -Messages $messages
        Assert-EvorchImages @product
    }
    if ([IO.File]::ReadAllText($dep) -cne 'original' -or [IO.File]::ReadAllText($driver) -cne 'fixture') {
        throw 'Publishing changed a dependency or fixture'
    }
    [IO.File]::WriteAllText($dep, 'new dependency')
    Assert-EvorchImages @product
    if ($IsWindows) {
        $lock = [IO.File]::Open($image, 'Open', 'Read', 'Read')
        try {
            $blocked = $false
            try { Publish-EvorchImages @product -Messages $messages }
            catch [System.Management.Automation.MethodInvocationException] { $blocked = $true }
            if (!$blocked -or (Get-ChildItem -LiteralPath $dir.FullName -Filter '*.tmp')) {
                throw 'Replacing a locked image must fail without leaving copies'
            }
        } finally { $lock.Dispose() }
        Assert-EvorchImages @product
    }
    [IO.File]::WriteAllText($image, 'changed worker')
    Confirm-Refusal { Assert-EvorchImages @product } 'changed during'
    $deps = New-Item -ItemType Directory -Path (Join-Path $dir.FullName 'deps')
    $gui = Join-Path $deps.FullName 'gui-1234567890abcdef.exe'
    [IO.File]::WriteAllText($gui, 'inert test')
    $record = @{
        reason = 'compiler-artifact'
        target = @{ name = 'gui'; kind = @('lib') }
        profile = @{ test = $true }
        manifest_path = (Get-Item -LiteralPath 'crates/gui/Cargo.toml').FullName
        executable = $gui
    }
    $harness = @{ BuildDir = $dir.FullName; Package = 'gui' }
    if ((Get-EvorchLibraryTest @harness -Artifacts $record) -ne $gui) { throw 'Wrong GUI image' }
    Confirm-Refusal { Get-EvorchLibraryTest @harness -Artifacts @($record, $record) } 'single library'
    $record.profile.test = $false
    Confirm-Refusal { Get-EvorchLibraryTest @harness -Artifacts $record } 'single library'
    $record.profile.test = $true
    $record.executable = Join-Path $dir.FullName (Split-Path -Leaf $gui)
    Confirm-Refusal { Get-EvorchLibraryTest @harness -Artifacts $record } 'Unexpected test image'
    $record.executable = $gui
    $record.manifest_path = (Get-Item -LiteralPath 'crates/tools/Cargo.toml').FullName
    Confirm-Refusal { Get-EvorchLibraryTest @harness -Artifacts $record } 'single library'
    Write-Host 'Standalone image and stale output controls passed'
} finally {
    $env:EVORCH_WINDOWS_JS_SHA256 = $previous
    Remove-Item -LiteralPath $dir.FullName -Force -Recurse
}

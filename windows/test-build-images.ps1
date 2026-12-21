#Requires -Version 7.0
# Inert images only. Exercise the same publisher as the real desktop build.
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/build-images.ps1"
. "$PSScriptRoot/package.ps1"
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
    # The package must contain only the tested files even when the source
    # folders also contain user registrations or unrelated build outputs.
    $source = Join-Path $dir.FullName 'source'
    $install = Join-Path $dir.FullName 'private'
    $package = Join-Path $dir.FullName 'new package'
    $alias = Join-Path $install 'shell-tools/lua'
    [IO.Directory]::CreateDirectory($install) | Out-Null
    $identities = @{}
    $tools = @(Get-EvorchPackagedTools)
    if ($tools.Count -ne 19 -or $tools -cnotcontains 'cat' -or $tools -ccontains 'coreutils') {
        throw 'Unexpected standalone tool inventory'
    }
    foreach ($name in $tools) {
        $image = Join-Path $dir.FullName "$name.exe"
        [IO.File]::WriteAllText($image, "inert $name")
        & "$PSScriptRoot/install-shell-tool.ps1" -Installation $install -Name $name -Program $image
        $identities[$name] = Get-EvorchToolIdentity $install $name
    }
    $extra = Join-Path $alias 'extra.dll'
    [IO.File]::WriteAllText($extra, 'fixture')
    Confirm-Refusal { Get-EvorchToolIdentity $install lua } 'Unexpected Lua'
    [IO.File]::Delete($extra)
    $inputFiles = @(
        'windows/README.md', 'windows/install-shell-tool.ps1'
        'NOTICE', 'LICENSE-APACHE', 'LICENSE-MIT', 'THIRD_PARTY_NOTICES.md'
        'target/debug/evorch.exe', 'target/debug/evorch-fixture.exe', 'target/debug/shell-tools/lua/tool.json'
        foreach ($item in 'rg.exe', 'rg-COPYING', 'rg-LICENSE-MIT', 'rg-UNLICENSE',
                          'fd.exe', 'fd-LICENSE-MIT', 'fd-LICENSE-APACHE', 'ignored.txt') {
            "target/debug/search/$item"
        }
    )
    foreach ($name in $inputFiles) {
        $path = Join-Path $source $name
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($path)) | Out-Null
        [IO.File]::WriteAllText($path, 'fixture')
    }
    $params = @{ ProfileName = 'debug'; Names = @('evorch'); Installation = $install; ToolIdentities = $identities }
    Push-Location -LiteralPath $source
    try {
        Export-EvorchDesktop @params -PackageDirectory $package
        $files = @(Get-ChildItem -LiteralPath $package -File -Recurse -Force)
        if ($files.Count -ne (14 + 2 * $tools.Count) -or $files.Name -contains 'evorch-fixture.exe' -or $files.Name -contains 'ignored.txt' -or
            [IO.File]::ReadAllText((Join-Path $source 'target/debug/shell-tools/lua/tool.json')) -cne 'fixture') {
            throw 'Unexpected desktop package'
        }
        foreach ($tool in $tools) {
            if ((Get-EvorchToolIdentity (Join-Path $package 'target/debug') $tool) -cne $identities[$tool]) {
                throw "Published $tool changed"
            }
        }
        foreach ($unexpected in 'Cat', 'coreutils', '../cat', 'local-rg') {
            Confirm-Refusal { Get-EvorchToolIdentity $install $unexpected } 'Unexpected package tool name'
        }
        Confirm-Refusal { Export-EvorchDesktop @params -PackageDirectory $package } 'exist'
        $program = Join-Path $install 'shell-tools/cat/cat.exe'
        [IO.File]::Move($program, "$program.tmp")
        Confirm-Refusal { Get-EvorchToolIdentity $install cat } 'Unexpected cat'
        [IO.File]::Move("$program.tmp", $program)
        $identities.cat = $identities.sort
        Confirm-Refusal { Export-EvorchDesktop @params -PackageDirectory "$package-1" } 'cat package changed'
        $identities.cat = Get-EvorchToolIdentity $install cat
        [IO.File]::AppendAllText((Join-Path $alias 'tool.json'), ' ')
        Confirm-Refusal { Export-EvorchDesktop @params -PackageDirectory "$package-2" } 'changed during'
        [IO.File]::AppendAllText((Join-Path $alias 'lua.exe'), 'changed')
        Confirm-Refusal { Get-EvorchToolIdentity $install lua } 'Mismatched Lua'
    } finally {
        Pop-Location
    }
    Write-Host 'Standalone image, package and stale output controls passed'
} finally {
    $env:EVORCH_WINDOWS_JS_SHA256 = $previous
    Remove-Item -LiteralPath $dir.FullName -Force -Recurse
}

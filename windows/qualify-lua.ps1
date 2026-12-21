#Requires -Version 7.0
# Build the interpreter tested and packaged by the desktop workflow.
# Use a separate PowerShell process to keep the developer shell out
# of the environment of Core and the test runner.
param([Parameter(Mandatory)][string]$Installation)
$ErrorActionPreference = 'Stop'
$fixture = Join-Path $Installation ("lua-fixture-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $fixture | Out-Null
try {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $archive = Join-Path $fixture 'lua.tar.gz'
    # https://www.lua.org/ftp/ publishes the SHA-256 of each release.
    $url = 'https://www.lua.org/ftp/lua-5.4.8.tar.gz'
    $sha256 = '4f18ddae154e793e46eeab727c59ef1c0c0c2b744e7b94219710d76f530629ae'
    curl.exe --disable --fail --silent --show-error --proto '=https' --retry 2 --max-time 45 --output $archive $url
    if ($LASTEXITCODE -or (Get-FileHash -LiteralPath $archive).Hash -ne $sha256) {
        throw 'Could not verify the Lua test source'
    }
    tar.exe -xzf $archive -C $fixture lua-5.4.8/src
    if ($LASTEXITCODE) { throw 'Could not extract Lua' }
    Write-Host "Lua test sources took $($timer.ElapsedMilliseconds) ms"
    $timer.Restart()
    $finder = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
    $vs = & $finder -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($LASTEXITCODE -or !$vs) { throw 'Expected the Visual Studio x64 build tools' }
    & "$vs/Common7/Tools/Launch-VsDevShell.ps1" -Arch amd64 -HostArch amd64 -SkipAutomaticLocation
    $tools = Join-Path $env:VCToolsInstallDir 'bin/Hostx64/x64'
    $src = Join-Path $fixture 'lua-5.4.8/src'
    $sources = @(Get-ChildItem -LiteralPath $src -File -Filter '*.c' | Where-Object Name -ne 'luac.c')
    if ($sources.Count -ne 33 -or $sources.Name -notcontains 'lua.c') { throw 'Unexpected Lua source set' }
    $image = Join-Path $fixture 'lua.exe'
    Push-Location -LiteralPath $fixture
    try {
        $inputs = $sources.FullName
        & "$tools/cl.exe" /nologo /MT /O1 /MP2 /D_CRT_SECURE_NO_WARNINGS /Felua.exe @inputs /link /MACHINE:X64 /INCREMENTAL:NO
        if ($LASTEXITCODE) { throw 'Could not build the single-image Lua interpreter' }
        $info = & "$tools/dumpbin.exe" /nologo /headers /dependents $image
        if ($LASTEXITCODE -or !($info -match '^\s*8664\s')) { throw 'Expected an x64 image' }
        $imports = @($info | ForEach-Object { $_.Trim() } | Where-Object { $_ -match '\.dll$' })
        if ($imports -notcontains 'kernel32.dll' -or ($imports -notmatch '^(kernel32|advapi32|bcrypt|user32)\.dll$')) {
            throw "Unexpected Lua imports $imports"
        }
    } finally {
        Pop-Location
    }
    Write-Host "Lua test image took $($timer.ElapsedMilliseconds) ms"
    # Never execute the interpreter on the build host outside isolation.
    & "$PSScriptRoot/install-shell-tool.ps1" -Installation $Installation -Name lua -Program $image
} finally {
    [IO.Directory]::Delete($fixture, $true)
}

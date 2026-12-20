#Requires -Version 7.0
# CEF requires the stock bootstrap and client DLL to share a basename.
# Keep the bundled graphics loaders out of the desktop's DLL search path.
param(
    [Parameter(Mandatory)] [string] $BuildDir,
    [Parameter(Mandatory)] [string] $Destination,
    [Parameter(Mandatory)] [string] $CefDir
)
$ErrorActionPreference = 'Stop'
$client = Join-Path $BuildDir 'evorch_renderer.dll'
$bootstrap = Join-Path $CefDir 'bootstrapc.exe'
$runtime = @(
    'icudtl.dat', 'v8_context_snapshot.bin',
    'chrome_100_percent.pak', 'chrome_200_percent.pak', 'resources.pak',
    'vk_swiftshader_icd.json', 'CREDITS.html', 'LICENSE.txt'
)
$runtime += Get-Content -LiteralPath "$PSScriptRoot/../renderer-ipc/src/windows/cef-dlls.txt"
$files = @($runtime | ForEach-Object { Join-Path $CefDir $_ })
foreach ($path in $files + @($client, $bootstrap, (Join-Path $CefDir 'locales/en-US.pak'))) {
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Missing Windows renderer component at $path"
    }
}
$bundle = New-Item -ItemType Directory -Path $Destination
Copy-Item -LiteralPath $bootstrap -Destination (Join-Path $bundle.FullName 'evorch-renderer.exe')
Copy-Item -LiteralPath $client -Destination (Join-Path $bundle.FullName 'evorch-renderer.dll')
Copy-Item -LiteralPath $files -Destination $bundle.FullName
Copy-Item -LiteralPath (Join-Path $CefDir 'locales') -Destination $bundle.FullName -Recurse

# Run after cargo build --release -p evorch-renderer --lib on Windows/MSVC.
# The cef-dll-sys build copies the matching runtime to the Cargo output folder.
# CEF 138+ requires the stock bootstrap and client DLL to share a basename.
# https://chromiumembedded.github.io/cef/sandbox_setup
param(
    [Parameter(Mandatory)] [string] $BuildDir,
    [Parameter(Mandatory)] [string] $Destination,
    [string] $CefDir = $BuildDir
)
$ErrorActionPreference = 'Stop'
$client = Join-Path $BuildDir 'evorch_renderer.dll'
$bootstrap = Join-Path $CefDir 'bootstrapc.exe'
foreach ($path in @($client, $bootstrap, (Join-Path $CefDir 'libcef.dll'),
    (Join-Path $CefDir 'icudtl.dat'), (Join-Path $CefDir 'locales/en-US.pak'))) {
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Missing Windows renderer component at $path"
    }
}
# Keep the packaged bootstrap separate from Cargo's standalone binary.
if (Test-Path -LiteralPath $Destination) {
    throw 'Choose a new directory for the renderer bundle.'
}
$bundle = New-Item -ItemType Directory -Path $Destination
Copy-Item -LiteralPath $bootstrap -Destination (Join-Path $bundle.FullName 'evorch-renderer.exe')
Copy-Item -LiteralPath $client -Destination (Join-Path $bundle.FullName 'evorch-renderer.dll')
Copy-Item -LiteralPath (Join-Path $CefDir 'locales') -Destination $bundle.FullName -Recurse
Get-ChildItem -LiteralPath $CefDir -File | Where-Object {
    $_.Name -in @('libcef.dll', 'chrome_elf.dll', 'd3dcompiler_47.dll', 'libEGL.dll',
        'libGLESv2.dll', 'dxcompiler.dll', 'dxil.dll', 'vulkan-1.dll', 'vk_swiftshader.dll',
        'vk_swiftshader_icd.json', 'icudtl.dat', 'CREDITS.html') -or
    $_.Extension -in @('.pak', '.bin')
} | Copy-Item -Destination $bundle.FullName

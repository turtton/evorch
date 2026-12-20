#Requires -Version 7.0
# Keep the CEF version in sync with scripts/setup-cef.sh and cef-dll-sys.
# Only the compressed archive can be reused. Never trust a cached extraction.
param(
    [Parameter(Mandatory)] [string] $Archive,
    [Parameter(Mandatory)] [string] $Destination
)
$ErrorActionPreference = 'Stop'
$name = 'cef_binary_154.0.34+g14c5a08+chromium-154.0.8037.98_windows64_minimal.tar.bz2'
$digest = 'c81c34d048d87276f4a18f0b000206710a1709bb67dd658948b87100e1a538da'
$timer = [Diagnostics.Stopwatch]::StartNew()
if (!(Test-Path -LiteralPath $Archive -PathType Leaf)) {
    Invoke-WebRequest "https://cef-builds.spotifycdn.com/$name" -OutFile $Archive -MaximumRetryCount 3
}
if ((Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash -ne $digest) {
    throw "SHA-256 mismatch for $name"
}
$linuxPin = Get-Content -LiteralPath (Join-Path $PSScriptRoot '../scripts/setup-cef.sh') -Raw
if (!$linuxPin.Contains($name.Replace('_windows64_', '_linux64_'))) {
    throw 'Windows and Linux CEF versions must match'
}
Write-Host "Verified $name in $($timer.ElapsedMilliseconds) ms"
$timer.Restart()
$dist = New-Item -ItemType Directory -Path $Destination
tar -xjf $Archive -C $dist.FullName --strip-components=1
if ($LASTEXITCODE) { throw 'CEF extraction failed' }
# Use the flat layout and archive metadata expected by download-cef.
foreach ($directory in 'Release', 'Resources') {
    $source = Join-Path $dist.FullName $directory
    Get-ChildItem -LiteralPath $source | Move-Item -Destination $dist.FullName
}
@{ name = $name; type = 'minimal'; sha1 = 'be54bbaf3222191dec59ffd9c9ec7e8a7f44a26d' } |
    ConvertTo-Json | Set-Content -LiteralPath (Join-Path $dist.FullName 'archive.json') -Encoding utf8NoBOM
Write-Host "Unpacked Windows CEF in $($timer.ElapsedMilliseconds) ms"

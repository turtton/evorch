#Requires -Version 7.0
# Use only pinned single-command programs. Keep the upstream license
# in THIRD_PARTY_NOTICES.md. Only the isolated worker tests may launch them.
param([Parameter(Mandatory)][string]$Installation)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/package.ps1"
$fixture = Join-Path $Installation ("coreutils-fixture-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $fixture | Out-Null
try {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $base = 'coreutils-0.13.0-x86_64-pc-windows-msvc'
    $url = "https://github.com/uutils/coreutils/releases/download/0.13.0/$base.zip"
    $archive = Join-Path $fixture 'tools.zip'
    $sha256 = 'a91c36e1abc911d47a835877f58bac9ac5ad00f01a1fb076d1012a2f39b4c8d0'
    curl.exe --disable --fail --location --silent --show-error --proto '=https' --retry 2 --retry-max-time 90 --max-time 60 --max-filesize 71464256 --output $archive $url
    if ($LASTEXITCODE -or (Get-Item -LiteralPath $archive).Length -ne 71464256 -or
        (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $sha256) {
        throw 'Could not verify the uutils coreutils archive'
    }
    Write-Host "Coreutils archive took $($timer.ElapsedMilliseconds) ms"
    $timer.Restart()
    $zip = [IO.Compression.ZipFile]::OpenRead($archive)
    try {
        foreach ($part in (Get-EvorchCoreutils).GetEnumerator()) {
            $name = $part.Key
            $member = "$base/$name.exe"
            $entries = @($zip.Entries | Where-Object { $_.FullName -ieq $member })
            if ($entries.Count -ne 1 -or $entries[0].FullName -cne $member -or
                $entries[0].Length -ne $part.Value.Bytes) { throw "Unexpected archive entry for $name" }
            $image = Join-Path $fixture "$name.exe"
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0], $image)
            if ((Get-FileHash -LiteralPath $image -Algorithm SHA256).Hash -cne $part.Value.Sha256) {
                throw "Could not verify the $name executable"
            }
            & "$PSScriptRoot/install-shell-tool.ps1" -Installation $Installation -Name $name -Program $image
            $identity = Get-EvorchToolIdentity $Installation $name
            if (!$identity.StartsWith($part.Value.Sha256, [StringComparison]::Ordinal)) {
                throw "Installed $name image changed"
            }
        }
    } finally {
        $zip.Dispose()
    }
    Write-Host "Coreutils installation took $($timer.ElapsedMilliseconds) ms"
} finally {
    [IO.Directory]::Delete($fixture, $true)
}

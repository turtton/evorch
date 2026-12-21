#Requires -Version 7.0
# Stage the exact portable x64 search tools checked by the LPAC launcher.
# Nothing downloaded by this script runs on the build host.
param([ValidateSet('debug','release')][string]$ProfileName = 'debug')
$ErrorActionPreference = 'Stop'
$cache = 'target/search-cache'
$dest = "target/$ProfileName/search"
New-Item -ItemType Directory -Path $cache, $dest -Force | Out-Null
$licenses = @{
    'rg.exe' = @('COPYING','LICENSE-MIT','UNLICENSE')
    'fd.exe' = @('LICENSE-MIT','LICENSE-APACHE')
}
$manifest = Import-Csv -LiteralPath crates/windows-security/search-tools.txt -Delimiter ' '
if ($manifest.Count -ne $licenses.Count) { throw 'Unexpected search tool manifest' }
foreach ($tool in $manifest) {
    $name = $tool.name
    if (!$licenses.ContainsKey($name)) { throw "Unsupported search tool: $name" }
    $base = [IO.Path]::GetFileNameWithoutExtension($tool.url)
    $archive = Join-Path $cache "$base.zip"
    if (!(Test-Path -LiteralPath $archive -PathType Leaf) -or
        (Get-FileHash -LiteralPath $archive).Hash -ne $tool.archive_sha256) {
        curl.exe --fail --location --retry 3 --max-time 90 --proto '=https' --output $archive $tool.url
        if ($LASTEXITCODE -or (Get-FileHash -LiteralPath $archive).Hash -ne $tool.archive_sha256) {
            throw "Invalid archive for $name"
        }
    }
    $zip = [IO.Compression.ZipFile]::OpenRead($archive)
    try {
        $prefix = [IO.Path]::GetFileNameWithoutExtension($name)
        foreach ($item in @($name) + $licenses[$name]) {
            $entry = $zip.GetEntry("$base/$item")
            if (!$entry) { throw "Missing $base/$item" }
            $target = if ($name -eq $item) { $item } else { "$prefix-$item" }
            $tmp = Join-Path $dest "$([guid]::NewGuid()).tmp"
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $tmp)
            try {
                if ($item -eq $name -and ($entry.Length -ne [long]$tool.size -or
                    (Get-FileHash -LiteralPath $tmp).Hash -ne $tool.exe_sha256)) {
                    throw "Invalid executable for $name"
                }
                [IO.File]::Move($tmp, (Join-Path $dest $target), $true)
            } finally {
                if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Force }
            }
        }
    } finally {
        $zip.Dispose()
    }
    Write-Host "Verified $base"
}

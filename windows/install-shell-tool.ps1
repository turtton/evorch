#Requires -Version 7.0
# Copy an explicitly selected local tool without executing it or fetching
# dependencies. The caller chooses the installation and verifies the source.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Installation,
    [Parameter(Mandatory)][string]$Name,
    [Parameter(Mandatory)][string]$Program,
    [string[]]$Library = @()
)
$ErrorActionPreference = 'Stop'
$devices = '^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\.|$)'
if ($Name -cnotmatch '\A[a-z0-9][a-z0-9_-]{0,47}\z' -or $Name -match $devices) {
    throw 'Choose a lowercase tool name with 1 to 48 letters, digits, hyphens or underscores'
}
function Get-LocalToolItem([string]$Path) {
    if ($IsWindows -and ($Path -match '^[\\/]{2}' -or $Path -match '^(?:[A-Za-z]:)?[^:]*:.*:')) {
        throw 'Use local files on a fixed drive'
    }
    $item = Get-Item -Force -LiteralPath $Path
    if ($item.PSProvider.Name -ne 'FileSystem') { throw 'Expected a filesystem path' }
    if ($IsWindows -and ($item.FullName -notmatch '^[A-Za-z]:\\[^:]+$' -or
        [IO.DriveInfo]::new($item.PSDrive.Root).DriveType -ne 'Fixed')) {
        throw 'Use local files on a fixed drive'
    }
    $p = $item
    while ($null -ne $p) {
        if ($p.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Links are unsupported' }
        $p = if ($p -is [IO.FileInfo]) { $p.Directory } else { $p.Parent }
    }
    return $item
}
$root = Get-LocalToolItem $Installation
if (!$root.PSIsContainer) { throw 'Expected the directory containing evorch-core.exe' }
if ($Library.Count -gt 31) { throw 'Choose at most 31 DLLs' }
$seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
$remaining = 256MB
$inputs = foreach ($path in (@($Program) + $Library)) {
    $file = Get-LocalToolItem $path
    $extension = if ($seen.Count -eq 0) { '.exe' } else { '.dll' }
    if ($file.PSIsContainer -or $file.Extension -ne $extension -or
        $file.Name -cnotmatch '\A[A-Za-z0-9][A-Za-z0-9+_.-]{0,127}\z' -or
        $file.Name -match $devices -or !$seen.Add($file.Name)) {
        throw 'Expected one EXE followed by uniquely named DLLs'
    }
    if ($IsWindows -and (Get-Item -LiteralPath $file.FullName -Stream * | Where-Object Stream -ne ':$DATA')) {
        throw 'A file has additional data streams. Check its origin before installing it.'
    }
    if ($file.Length -eq 0 -or $file.Length -gt $remaining) { throw 'Empty file or bundle larger than 256 MiB' }
    $remaining -= $file.Length
    $file
}
$folder = Join-Path $root.FullName 'shell-tools'
[IO.Directory]::CreateDirectory($folder) | Out-Null
$base = (Get-LocalToolItem $folder).FullName
$dest = Join-Path $base $Name
if (Test-Path -LiteralPath $dest) { throw 'This tool name is already installed' }
$temp = Join-Path $base ('.install-' + [Guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($temp) | Out-Null
try {
    $files = foreach ($item in $inputs) {
        $copy = Join-Path $temp $item.Name
        [IO.File]::Copy($item.FullName, $copy)
        $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $copy).Hash
        @{name=$item.Name; sha256=$hash}
    }
    $doc = @{version=1; program=$inputs[0].Name; files=@($files)} | ConvertTo-Json -Depth 4 -Compress
    [IO.File]::WriteAllText((Join-Path $temp 'tool.json'), $doc, [Text.UTF8Encoding]::new($false))
    [IO.Directory]::Move($temp, $dest)
    Write-Host "Installed @$Name in $dest"
} finally {
    if ([IO.Directory]::Exists($temp)) { [IO.Directory]::Delete($temp, $true) }
}

#Requires -Version 7.0
# Copy an explicitly selected local tool without executing it or fetching
# dependencies. The caller chooses the installation and verifies the source.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Installation,
    [Parameter(Mandatory)][string]$Name,
    [Parameter(Mandatory)][string]$Program,
    [string[]]$Library = @(),
    [ValidateNotNullOrEmpty()][string]$PythonZip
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
$version = 1
$paths = @($Program) + $Library
if ($PSBoundParameters.ContainsKey('PythonZip')) {
    $version = 2
    $paths += $PythonZip
}
$remaining = 256MB
$inputs = foreach ($path in $paths) {
    $file = Get-LocalToolItem $path
    $extension = if ($seen.Count -eq 0) { '.exe' }
        elseif ($version -eq 2 -and $seen.Count -eq $paths.Count - 1) { '.zip' }
        else { '.dll' }
    if ($file.PSIsContainer -or $file.Extension -ne $extension -or
        $file.Name -cnotmatch '\A[A-Za-z0-9][A-Za-z0-9+_.-]{0,127}\z' -or
        $file.Name -match $devices -or !$seen.Add($file.Name)) {
        throw 'Expected one EXE, uniquely named DLLs and optionally a Python ZIP'
    }
    if ($IsWindows -and (Get-Item -LiteralPath $file.FullName -Stream * | Where-Object Stream -ne ':$DATA')) {
        throw 'A file has additional data streams. Check its origin before installing it.'
    }
    if ($file.Length -eq 0 -or $file.Length -gt $remaining) { throw 'Empty file or bundle larger than 256 MiB' }
    $remaining -= $file.Length
    $file
}
if ($version -eq 2) {
    $zip = $inputs[-1]
    if ($inputs[0].Name -cne 'python.exe' -or $zip.Name -cnotmatch '\Apython3[1-9][0-9]\.zip\z') {
        throw 'Use python.exe and its python3NN.zip from the same Windows embeddable package'
    }
    $runtime = $zip.BaseName + '.dll'
    $allowed = @($runtime, 'python3.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')
    if (!$Library.Count -or $runtime -cnotin $inputs.Name -or
        ($inputs[1..$Library.Count] | Where-Object { $_.Name -cnotin $allowed })) {
        throw 'Select the matching Python runtime DLL and only its optional python3 and VC runtime DLLs'
    }
    # Never import site or add the working directory to the initial search path.
    $config = [Text.Encoding]::ASCII.GetBytes($zip.Name + [char]10)
    if ($remaining -lt $config.Length) { throw 'Bundle larger than 256 MiB' }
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
    if ($version -eq 2) {
        $nameFile = $zip.BaseName + '._pth'
        $configFile = Join-Path $temp $nameFile
        [IO.File]::WriteAllBytes($configFile, $config)
        $files += @{name=$nameFile; sha256=(Get-FileHash -Algorithm SHA256 -LiteralPath $configFile).Hash}
    }
    $doc = @{version=$version; program=$inputs[0].Name; files=@($files)} | ConvertTo-Json -Depth 4 -Compress
    [IO.File]::WriteAllText((Join-Path $temp 'tool.json'), $doc, [Text.UTF8Encoding]::new($false))
    [IO.Directory]::Move($temp, $dest)
    Write-Host "Installed @$Name in $dest"
} finally {
    if ([IO.Directory]::Exists($temp)) { [IO.Directory]::Delete($temp, $true) }
}

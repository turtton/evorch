#Requires -Version 7.0
# Private test installation only. Never add the interpreter to the distribution.
param([Parameter(Mandatory)][string]$Installation)
$ErrorActionPreference = 'Stop'
$fixture = Join-Path $Installation ("python-fixture-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $fixture -ErrorAction Stop | Out-Null
try {
    # Windows embeddable package, x64. Check the archive before opening
    # it, and copy only the six inputs for this isolated test.
    $url = 'https://www.python.org/ftp/python/3.14.11/python-3.14.11-embed-amd64.zip'
    $sha256 = '52b9775fe08eb7344068fb2ea161482cd78fdccbbe921603271cd60aaaec5964'
    $archive = Join-Path $fixture 'embed.zip'
    curl.exe --disable --fail --location --proto '=https' --retry 2 --max-time 45 --output $archive $url
    if ($LASTEXITCODE -or (Get-FileHash -LiteralPath $archive).Hash -ne $sha256) {
        throw 'Could not verify the CPython test package'
    }
    $dlls = @('python314.dll','python3.dll','vcruntime140.dll','vcruntime140_1.dll')
    $zip = [IO.Compression.ZipFile]::OpenRead($archive)
    try {
        foreach ($name in @('python.exe','python314.zip') + $dlls) {
            [IO.Compression.ZipFileExtensions]::ExtractToFile($zip.GetEntry($name), (Join-Path $fixture $name))
        }
    } finally {
        $zip.Dispose()
    }
    $libraries = foreach ($name in $dlls) { Join-Path $fixture $name }
    & "$PSScriptRoot/install-shell-tool.ps1" -Installation $Installation -Name python-test `
        -Program (Join-Path $fixture 'python.exe') -Library $libraries -PythonZip (Join-Path $fixture 'python314.zip')
    # Only the private CI test installation gets these controls.
    # The harness acts as the entry point. The host never
    # executes a module from the package.
    $runtime = Join-Path $fixture 'python314.dll'
    $library = Join-Path $fixture 'python314.zip'
    $probe = Join-Path $fixture 'control'
    New-Item -ItemType Directory -Path $probe -ErrorAction Stop | Out-Null
    $control = Join-Path $probe 'python.exe'
    $harness = Join-Path $Installation 'windows_js.exe'
    Copy-Item -LiteralPath $harness -Destination $control -ErrorAction Stop
    & "$PSScriptRoot/install-shell-tool.ps1" -Installation $Installation -Name python-control `
        -Program $control -Library $libraries -PythonZip $library
    & "$PSScriptRoot/install-shell-tool.ps1" -Installation $Installation -Name python-minimum `
        -Program $control -Library $runtime -PythonZip $library
    foreach ($alias in @('python-control', 'python-minimum')) {
        $manifest = Get-Content -Raw -LiteralPath (Join-Path $Installation "shell-tools/$alias/tool.json") | ConvertFrom-Json
        if ($manifest.files[0].sha256 -ne (Get-FileHash -LiteralPath $harness).Hash) {
            throw 'Mismatched loader control'
        }
    }
} finally {
    [IO.Directory]::Delete($fixture, $true)
}

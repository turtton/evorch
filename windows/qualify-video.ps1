# Install only the two static tools for the duration of the native test.
# This file is for disposable GitHub-hosted Windows runners.
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'Use a disposable GitHub-hosted runner for this test installation.'
}
$base = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'ffmpeg'
if (Test-Path -LiteralPath $base) {
    throw 'Refusing to replace an existing FFmpeg installation.'
}
$version = '9.1'
$release = "ffmpeg-$version-essentials_build"
$url = "https://github.com/GyanD/codexffmpeg/releases/download/$version/$release.zip"
$sha256 = 'b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd'
$archive = Join-Path $env:RUNNER_TEMP "$release.zip"
curl.exe --location --fail --retry 3 --max-time 120 --output $archive $url
if ($LASTEXITCODE -ne 0 -or (Get-FileHash -LiteralPath $archive).Hash -ne $sha256) {
    throw 'FFmpeg archive verification failed.'
}
$bin = Join-Path $base 'bin'
New-Item -ItemType Directory -Path $bin -ErrorAction Stop | Out-Null
$zip = [IO.Compression.ZipFile]::OpenRead($archive)
try {
    foreach ($name in 'ffmpeg.exe', 'ffprobe.exe') {
        $entry = $zip.GetEntry("$release/bin/$name")
        if (!$entry) { throw "Missing $name" }
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $bin $name))
    }
} finally {
    $zip.Dispose()
}

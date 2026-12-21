# Check the installed Core, in a fresh configuration unrelated to the
# handoff tests. Web access remains off in an ordinary installation.
param(
    [Parameter(Mandatory)][string]$Bin,
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$Dist
)
$ErrorActionPreference = 'Stop'
# Push-Location does not set the directory inherited by Process.Start.
# Keep the verified config and binaries outside Core's project.
$projectDir = New-Item -ItemType Directory -Path (Join-Path $Root "web-project-$([guid]::NewGuid())")
function Start-Installed([string]$Program, [string[]]$Arguments) {
    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path $Bin "$Program.exe"))
    $start.WorkingDirectory = $projectDir.FullName
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    foreach ($arg in $Arguments) { $start.ArgumentList.Add($arg) }
    return [Diagnostics.Process]::Start($start)
}
function Close-Installed([Diagnostics.Process]$Child) {
    try {
        if (!$Child.HasExited) { $Child.Kill($true) }
        if (!$Child.WaitForExit(10000)) { throw 'Installed process did not exit' }
    } finally { $Child.Dispose() }
}
function Invoke-Installed([string]$Program, [string[]]$Arguments, [int]$Expected = 0) {
    $child = Start-Installed $Program $Arguments
    try {
        $output = $child.StandardOutput.ReadToEndAsync()
        if (!$child.WaitForExit(30000) -or !$output.Wait(5000) -or $child.ExitCode -ne $Expected) {
            throw "Installed $Program failed or timed out"
        }
        return $output.Result.Trim()
    } finally { Close-Installed $child }
}

$manifest = Get-Content -LiteralPath (Join-Path $Dist 'dist-manifest.json') -Raw | ConvertFrom-Json
$digest = Invoke-Installed evorch-core @('--print-web-ui-digest')
if ($manifest.schema -ne 1 -or $digest -cnotmatch '^sha256:[0-9a-f]{64}$' -or $digest -cne $manifest.digest) {
    throw 'Core does not embed the expected web UI'
}
$wasm = @(Get-ChildItem -LiteralPath $Dist -File | Where-Object Name -CMatch '^evorch-web_bg\.[a-f0-9]{12}\.wasm$')
if ($wasm.Count -ne 1) { throw 'Expected exactly one wasm UI' }

# Let Core create its private directory. A relay with no server must
# return exit code 3 and must never open a database or start the service.
$config = Join-Path $Root "web-$([guid]::NewGuid())"
$reply = Invoke-Installed evorch-core @('connect-stdio', '--config-dir', $config) 3
if ($reply -or (Test-Path -LiteralPath "$config/evorch-events.db")) { throw 'Unexpected relay side effect' }
Set-Content -LiteralPath "$config/config.toml" -Encoding utf8NoBOM -Value @(
    'version = 3', '[web]', 'port = 0', '[core]', 'idle_grace_secs = 3600'
)
$core = Start-Installed evorch-core @('--config-dir', $config, '--foreground', '--web')
try {
    $line = $core.StandardOutput.ReadLineAsync()
    if (!$line.Wait(45000)) { throw 'No web Core readiness line' }
    $ready = $line.Result | ConvertFrom-Json
    if ($ready.status -ne 'ready' -or $ready.web -cnotmatch '^127\.0\.0\.1:([1-9][0-9]{0,4})$' -or
        [int]$Matches[1] -gt 65535) { throw 'Core did not report a loopback port' }
    $handler = [Net.Http.HttpClientHandler]::new()
    $handler.UseProxy = $false
    $handler.AllowAutoRedirect = $false
    $handler.AutomaticDecompression = [Net.DecompressionMethods]::None
    $client = [Net.Http.HttpClient]::new($handler)
    try {
        $client.Timeout = [TimeSpan]::FromSeconds(15)
        $client.MaxResponseContentBufferSize = 64MB
        $client.DefaultRequestHeaders.Add('Accept-Encoding', 'identity')
        foreach ($name in 'index.html', $wasm[0].Name) {
            $path = if ($name -eq 'index.html') { '/' } else { "/$name" }
            $response = $client.GetAsync("http://$($ready.web)$path").GetAwaiter().GetResult()
            try {
                if ($response.StatusCode -ne 200) { throw "Web UI failed at $path" }
                if ($path -eq '/') {
                    $csp = $response.Headers.GetValues('Content-Security-Policy') -join ' '
                    if (!$csp.Contains("script-src 'self' 'wasm-unsafe-eval'")) { throw 'Missing wasm CSP' }
                } elseif ($response.Content.Headers.ContentType.MediaType -ne 'application/wasm') {
                    throw 'Incorrect wasm media type'
                }
                $stream = $response.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
                $served = Get-FileHash -Algorithm SHA256 -InputStream $stream
                $file = Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $Dist $name)
                if ($served.Hash -cne $file.Hash) { throw "Wrong web UI bytes at $path" }
            } finally { $response.Dispose() }
        }
    } finally { $client.Dispose() }
    $stop = Invoke-Installed evorch @('core', 'stop', '--yes', '--user-config', $config)
    if ($stop -notmatch '(?m)^Seal confirmed ' -or !$core.WaitForExit(15000) -or $core.ExitCode) {
        throw 'Web Core did not seal and stop'
    }
    Write-Host "Installed Core served the verified web UI at / and its wasm module ($digest)"
} finally { Close-Installed $core }

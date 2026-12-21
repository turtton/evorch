# Build-time only. A Cargo output may be another hard link to the image in
# deps. Core and workbench handoffs intentionally refuse such installations.
function Publish-EvorchImages {
    param(
        [string] $BuildDir,
        [string[]] $Names,
        [string[]] $Fixtures = @(),
        [string[]] $Messages
    )
    # Check every output before replacing any name. A successful Cargo
    # invocation can still target another architecture or directory.
    $bins = @(
        foreach ($line in $Messages) {
            if ($line -notmatch '"executable"\s*:\s*"') { continue }
            $record = ConvertFrom-Json -InputObject $line
            if ($record.reason -ceq 'compiler-artifact' -and !$record.profile.test -and
                $record.target.kind -ccontains 'bin') { $record }
        }
    )
    $images = foreach ($name in ($Names + $Fixtures)) {
        $artifact = @($bins | Where-Object { $_.target.name -ceq $name })
        $source = Get-Item -LiteralPath (Join-Path $BuildDir "$name.exe") -ErrorAction Stop
        if ($artifact.Count -ne 1 -or $source.PSIsContainer -or
            ($source.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            ![string]::Equals($source.FullName, $artifact[0].executable, [StringComparison]::OrdinalIgnoreCase)) {
            throw "Expected one Cargo binary for $name in $BuildDir. Check your Cargo build target."
        }
        if ($name -cin $Names) { $source.FullName }
    }
    $timer = [Diagnostics.Stopwatch]::StartNew()
    foreach ($path in $images) {
        $copy = "$path.$([guid]::NewGuid()).tmp"
        [IO.File]::Copy($path, $copy)
        try {
            [IO.File]::Move($copy, $path, $true)
        } finally {
            [IO.File]::Delete($copy)
        }
    }
    Write-Host "Prepared $($Names.Count) standalone executables in $($timer.ElapsedMilliseconds) ms"
}

function Assert-EvorchImages {
    param([string] $BuildDir, [string[]] $Names)
    foreach ($name in $Names) {
        $path = Join-Path $BuildDir "$name.exe"
        $image = Get-Item -LiteralPath $path -ErrorAction Stop
        if ($image.PSIsContainer -or $image.LinkType -or
            ($image.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Expected a standalone executable for $name"
        }
        $digest = switch ($name) {
            'evorch-js-worker' { $env:EVORCH_WINDOWS_JS_SHA256 }
            'evorch-git-worker' { $env:EVORCH_WINDOWS_GIT_SHA256 }
        }
        if ($name -in 'evorch-js-worker', 'evorch-git-worker' -and
            (!$digest -or (Get-FileHash -Algorithm SHA256 -LiteralPath $path).Hash -ne $digest)) {
            throw "Worker $name changed during the desktop build"
        }
    }
}

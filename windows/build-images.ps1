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

# Only accept the library harness reported by this Cargo invocation.
# A previous feature set can leave more than one binary in deps.
function Get-EvorchLibraryTest {
    param([object[]] $Artifacts, [string] $BuildDir, [ValidateSet('gui','storage','tools')][string] $Package)
    $library = @($Artifacts | Where-Object {
        $_.reason -ceq 'compiler-artifact' -and $_.profile.test -eq $true -and
        $_.target.name -ceq $Package -and $_.target.kind -ccontains 'lib' -and $_.executable
    })
    $manifest = (Get-Item -LiteralPath "crates/$Package/Cargo.toml" -ErrorAction Stop).FullName
    if ($library.Count -ne 1 -or $library[0].manifest_path -ne $manifest) {
        throw "Expected a single library test from $manifest"
    }
    $folder = Get-Item -LiteralPath $BuildDir -ErrorAction Stop
    $deps = Get-Item -LiteralPath (Join-Path $folder.FullName 'deps') -ErrorAction Stop
    $file = [IO.Path]::GetFileName($library[0].executable)
    if ($file -cnotmatch "\A$Package-[0-9a-f]{16}\.exe\z" -or
        $library[0].executable -ne (Join-Path $deps.FullName $file)) {
        throw "Unexpected test image for $Package in $BuildDir"
    }
    $image = Get-Item -LiteralPath $library[0].executable -ErrorAction Stop
    foreach ($item in $folder.Parent, $folder, $deps, $image) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Unexpected test image link' }
    }
    if ($image.PSIsContainer) { throw 'Expected a test executable' }
    return $image.FullName
}

function Invoke-EvorchLibraryTest {
    param([string] $Image, [ValidateSet('gui','storage','tools')][string] $Package, [string[]] $Cases = @())
    # Match Cargo's working directory, runtime manifest variable and
    # RUST_TEST_THREADS setting in .cargo/config.toml.
    $previous = $env:CARGO_MANIFEST_DIR
    Push-Location -LiteralPath "crates/$Package" -ErrorAction Stop
    try {
        $env:CARGO_MANIFEST_DIR = $PWD.Path
        & $Image --test-threads 4 @Cases
        if ($LASTEXITCODE) { throw "$Package library tests failed" }
    } finally {
        Pop-Location
        $env:CARGO_MANIFEST_DIR = $previous
    }
}

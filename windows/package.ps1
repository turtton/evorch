# Build-time only. The private worker test installation also contains
# other local tools and harnesses. Only publish the two tested Lua files.
function Get-EvorchLuaIdentity([string] $Installation) {
    $tools = Get-Item -Force -LiteralPath (Join-Path $Installation 'shell-tools')
    $lua = Get-Item -Force -LiteralPath (Join-Path $tools.FullName 'lua')
    foreach ($folder in $tools, $lua) {
        if (!$folder.PSIsContainer -or ($folder.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'Invalid Lua package directory'
        }
    }
    $items = @(Get-ChildItem -Force -LiteralPath $lua.FullName)
    if ($items.Count -ne 2 -or $items.Name -cnotcontains 'lua.exe' -or $items.Name -cnotcontains 'tool.json' -or
        ($items | Where-Object { $_.PSIsContainer -or $_.LinkType -or ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) })) {
        throw 'Unexpected Lua package contents'
    }
    $path = Join-Path $lua.FullName 'tool.json'
    $manifest = Get-Content -Raw -LiteralPath $path | ConvertFrom-Json
    $image = (Get-FileHash -LiteralPath (Join-Path $lua.FullName 'lua.exe') -Algorithm SHA256).Hash
    if ($manifest.version -ne 1 -or $manifest.program -cne 'lua.exe' -or
        $manifest.files -isnot [array] -or $manifest.files.Count -ne 1 -or
        $manifest.files[0].name -cne 'lua.exe' -or $manifest.files[0].sha256 -ne $image) {
        throw 'Mismatched Lua package manifest'
    }
    return $image + (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
}

function Export-EvorchDesktop {
    param(
        [string] $PackageDirectory, [ValidateSet('debug','release')][string] $ProfileName,
        [string[]] $Names, [string] $Installation, [string] $LuaIdentity
    )
    # Never merge with an existing tree or publish a wildcard from target.
    if (Test-Path -LiteralPath $PackageDirectory) { throw 'The package directory already exists' }
    $package = New-Item -ItemType Directory -Path $PackageDirectory -ErrorAction Stop
    if ($package.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Invalid package directory' }
    $build = "target/$ProfileName"
    $root = Join-Path $package.FullName $build
    $paths = @(
        'windows/README.md', 'windows/install-shell-tool.ps1'
        'NOTICE', 'LICENSE-APACHE', 'LICENSE-MIT', 'THIRD_PARTY_NOTICES.md'
        foreach ($name in $Names) { "$build/$name.exe" }
        foreach ($item in 'rg.exe', 'rg-COPYING', 'rg-LICENSE-MIT', 'rg-UNLICENSE',
                          'fd.exe', 'fd-LICENSE-MIT', 'fd-LICENSE-APACHE') {
            "$build/search/$item"
        }
    )
    foreach ($path in $paths) {
        $source = Get-Item -LiteralPath $path -ErrorAction Stop
        if ($source.PSIsContainer -or ($source.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Invalid package input $path"
        }
        $target = Join-Path $package.FullName $path
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($target)) | Out-Null
        [IO.File]::Copy($source.FullName, $target)
    }
    [IO.Directory]::CreateDirectory((Join-Path $root 'shell-tools/lua')) | Out-Null
    foreach ($name in 'lua.exe', 'tool.json') {
        $path = "shell-tools/lua/$name"
        [IO.File]::Copy((Join-Path $Installation $path), (Join-Path $root $path))
    }
    if ((Get-EvorchLuaIdentity $root) -cne $LuaIdentity) { throw 'Lua package changed during tests' }
    Assert-EvorchImages -BuildDir $root -Names $Names
}

# Build-time only. The private worker test installation also contains
# other local tools and harnesses. Publish only the known executable and manifest pairs.
# The isolated package uses the standalone x64 MSVC images from uutils
# 0.13.0. This inventory controls extraction, testing and publication.
function Get-EvorchCoreutils {
    return [ordered]@{
        base64 = @{ Bytes = 1125376; Sha256 = '3962D1BC6445B2A2C62A88256FCD46242FA6B437AEB88AB21CF6D3EFFBF3643B' }
        cat = @{ Bytes = 1093632; Sha256 = '7C384F6378F58B44C6F0570531E524D9AFCBFD44F2C439BB7E0782DA8A6FDE3B' }
        cut = @{ Bytes = 1288704; Sha256 = '6F4F2C98962E38532B1B9875AAAA0E6829C2C6839E89DF4D48F9E5212EC59F70' }
        fold = @{ Bytes = 1166848; Sha256 = '88413971C2F40CA001FAAA98D0E4C2528D220DAEB2C0D86A7028FC9285261940' }
        head = @{ Bytes = 1337344; Sha256 = '264A428A57B1F02704EAEFAB56BA75F279E7F9A74D05174C51B3FB335149B934' }
        nl = @{ Bytes = 2472960; Sha256 = 'F71C9818457E14C0B2CF4084BC06D61A61782C2A34E80EF7B78D57DAB3426FDA' }
        od = @{ Bytes = 1321984; Sha256 = 'EDB86215EB3296EE819CD3164198A35B7D7CE314AA0196FB4F8C5A185D94BF7D' }
        paste = @{ Bytes = 1101824; Sha256 = '6E2206167D19611CF77DFE62BE0FC05C542E1B0B5EB314872E11EE80D9E29DBA' }
        printf = @{ Bytes = 1443840; Sha256 = 'CBCD310129CFCA9A6D0154F18B47764A1EDD7C828F366A822842CD039FF6DFAE' }
        seq = @{ Bytes = 1411584; Sha256 = '73436C6A02431F9ECA7DBC95F60C081A2C0A166B6F7BB602CA00CC7D2ECF7F9C' }
        sha256sum = @{ Bytes = 4202496; Sha256 = '85C21D55A2D2CD2E0861DB348D038C72ACA7922C00B2609FF7F98D1BC2386BC5' }
        sort = @{ Bytes = 3540992; Sha256 = '3A3D62B8A27BD3EE2E30B0E15A55D6A2B549C81EC77415E1B679BB9FC9857C5C' }
        tac = @{ Bytes = 2461184; Sha256 = '378218A772F843F7A39DD272A028CD1038BFEB70984A4F8476292313CC80DE79' }
        tail = @{ Bytes = 1722880; Sha256 = '49CA008DC8A0238EFB827E13707746DBADBE809A9AD3ACB8679A5831806444EF' }
        tr = @{ Bytes = 1253376; Sha256 = '21EAE507B8B887F3F10710712809BA313E61B2BE8BC60097B651E93447D70FCE' }
        truncate = @{ Bytes = 1209344; Sha256 = 'B68538294D2F0AB417591F73DEC84342C9D5AA667F10A1663DE942A1F930380E' }
        uniq = @{ Bytes = 1125888; Sha256 = '91B9E78399BF2358120DB8ACAB78446BE39C6B0F07DA84064DA49DF5C032BBF2' }
        wc = @{ Bytes = 1260544; Sha256 = '9680DF956CB282CDF55EE9AEBDF452E5B5D13D7AEDE2A80D684C4FE298B324E2' }
    }
}

function Get-EvorchPackagedTools {
    'lua'
    (Get-EvorchCoreutils).Keys
}

function Get-EvorchToolIdentity([string] $Installation, [string] $Name) {
    if ($Name -cnotin (Get-EvorchPackagedTools)) { throw 'Unexpected package tool name' }
    $tools = Get-Item -Force -LiteralPath (Join-Path $Installation 'shell-tools')
    $alias = Get-Item -Force -LiteralPath (Join-Path $tools.FullName $Name)
    foreach ($folder in $tools, $alias) {
        if (!$folder.PSIsContainer -or ($folder.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Invalid $Name package directory"
        }
    }
    $items = @(Get-ChildItem -Force -LiteralPath $alias.FullName)
    if ($items.Count -ne 2 -or $items.Name -cnotcontains "$Name.exe" -or $items.Name -cnotcontains 'tool.json' -or
        ($items | Where-Object { $_.PSIsContainer -or $_.LinkType -or ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) })) {
        throw "Unexpected $Name package contents"
    }
    $path = Join-Path $alias.FullName 'tool.json'
    $manifest = Get-Content -Raw -LiteralPath $path | ConvertFrom-Json
    $image = (Get-FileHash -LiteralPath (Join-Path $alias.FullName "$Name.exe") -Algorithm SHA256).Hash
    if ($manifest.version -ne 1 -or $manifest.program -cne "$Name.exe" -or
        $manifest.files -isnot [array] -or $manifest.files.Count -ne 1 -or
        $manifest.files[0].name -cne "$Name.exe" -or $manifest.files[0].sha256 -ne $image) {
        throw "Mismatched $Name package manifest"
    }
    return $image + (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
}

function Export-EvorchDesktop {
    param(
        [string] $PackageDirectory, [ValidateSet('debug','release')][string] $ProfileName,
        [string[]] $Names, [string] $Installation, [hashtable] $ToolIdentities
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
    foreach ($tool in Get-EvorchPackagedTools) {
        [IO.Directory]::CreateDirectory((Join-Path $root "shell-tools/$tool")) | Out-Null
        foreach ($name in "$tool.exe", 'tool.json') {
            $path = "shell-tools/$tool/$name"
            [IO.File]::Copy((Join-Path $Installation $path), (Join-Path $root $path))
        }
        if ((Get-EvorchToolIdentity $root $tool) -cne $ToolIdentities[$tool]) {
            throw "$tool package changed during tests"
        }
    }
    Assert-EvorchImages -BuildDir $root -Names $Names
}

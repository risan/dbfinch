# Signs the release build and writes its checksum, ready to attach to a release.
param(
    [Parameter(Mandatory)] [string] $Key,
    [string] $Exe = 'target/distribution/release/dbfinch.exe'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$exePath = (Resolve-Path (Join-Path $root $Exe)).Path
$version = [regex]::Match((Get-Content "$root/Cargo.toml" -Raw), '(?m)^version = "(\d+\.\d+\.\d+)"').Groups[1].Value
$public = [regex]::Match((Get-Content "$root/src/update.rs" -Raw), 'PUBLIC_KEY: &str = "([^"]+)"').Groups[1].Value
$signature = "$exePath.minisig"

if (-not $version -or -not $public) { throw 'Could not read the version or the public key.' }

# A static import shows up as the plain DLL name. Users may not have this one.
if ([Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($exePath)) -match '(?i)vcruntime\d+(_\d+)?\.dll') {
    throw 'This build needs the Visual C++ runtime. Build it with -Ctarget-feature=+crt-static.'
}

rsign sign -W -s $Key -x $signature -c 'DBFinch release' -t "dbfinch $version" $exePath | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'Signing failed.' }

# Installed copies do this same check, with the key they were built with.
rsign verify -P $public -x $signature $exePath
if ($LASTEXITCODE -ne 0) {
    Remove-Item $signature
    throw 'This key does not match the public key in src/update.rs.'
}

$hash = (Get-FileHash $exePath -Algorithm SHA256).Hash.ToLower()
Set-Content (Join-Path (Split-Path $exePath) 'SHA256SUMS.txt') "$hash  dbfinch.exe`n" -NoNewline
"Signed $version, SHA-256 $hash"

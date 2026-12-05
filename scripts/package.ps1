# Builds dist\LevelLimiting-<version>.zip: the release exe and the README.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot

Push-Location $root
try {
    cargo build --release
    if ($LASTEXITCODE) { throw 'cargo build failed' }
    $meta = cargo metadata --format-version 1 --no-deps | ConvertFrom-Json
} finally { Pop-Location }

$version = $meta.packages[0].version
$dist = Join-Path $root 'dist'
$app = Join-Path $dist 'LevelLimiting'
Remove-Item $dist -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $app | Out-Null
Copy-Item "$($meta.target_directory)\release\levellimiting.exe" "$app\LevelLimiting.exe"
Copy-Item "$root\README.md" $app

$zip = Join-Path $dist "LevelLimiting-$version.zip"
Compress-Archive "$app\*" $zip
"Built $zip"

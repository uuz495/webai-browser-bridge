param(
    [string]$TargetDir = (Join-Path $env:TEMP "webai-release-target"),
    [ValidateRange(1, 8)][int]$Jobs = 2
)

$ErrorActionPreference = "Stop"
$Repo = [System.IO.Path]::GetFullPath((Resolve-Path (Join-Path $PSScriptRoot "..")).Path)
$TargetDir = [System.IO.Path]::GetFullPath($TargetDir)
$UserHome = [System.IO.Path]::GetFullPath($env:USERPROFILE)
$TempRoot = Join-Path $TargetDir "tmp"
New-Item -ItemType Directory -Force -Path $TargetDir,$TempRoot | Out-Null

$env:CARGO_TARGET_DIR = $TargetDir
$env:CARGO_BUILD_JOBS = "$Jobs"
$env:CARGO_INCREMENTAL = "0"
$env:LZMA_API_STATIC = "1"
$env:TEMP = $TempRoot
$env:TMP = $TempRoot
Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
$sep = [char]0x1f
$SyntheticHome = "C:" + "\Users\" + "webai-builder"
$SyntheticRepo = "C:" + "\src\" + "webai"
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$UserHome=$SyntheticHome${sep}--remap-path-prefix=$Repo=$SyntheticRepo"

Push-Location $Repo
try {
    cargo build --release --workspace -j $Jobs
    if ($LASTEXITCODE -ne 0) { throw "cargo release build failed" }
} finally {
    Pop-Location
}

Write-Host "Release binaries: $(Join-Path $TargetDir 'release')"

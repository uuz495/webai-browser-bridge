param(
    [string]$Version = "0.2.0-alpha.2",
    [string]$BinaryRoot = "",
    [string]$OutputDir = ""
)

$ErrorActionPreference = "Stop"
$Repo = [System.IO.Path]::GetFullPath((Resolve-Path (Join-Path $PSScriptRoot "..")).Path)
if (-not $BinaryRoot) { $BinaryRoot = Join-Path $Repo "target\release" }
$BinaryRoot = [System.IO.Path]::GetFullPath($BinaryRoot)
if (-not $OutputDir) { $OutputDir = Join-Path $Repo "dist" }
$OutputDir = [System.IO.Path]::GetFullPath($OutputDir)
$Name = "webai-browser-bridge-$Version-windows-x64"
$Stage = Join-Path $OutputDir $Name
$Zip = Join-Path $OutputDir "$Name.zip"
$Sha = "$Zip.sha256"
$Required = @(
    "webai.exe", "webai-ask.exe", "webai-research.exe", "webai-implement.exe",
    "webai-inspect.exe", "webai-apply.exe", "webai-native-host.exe",
    "webai-dispatch-core.exe", "webai-gate.exe"
)

python (Join-Path $Repo "scripts\audit_public.py")
if ($LASTEXITCODE -ne 0) { throw "public source audit failed" }
foreach ($name in $Required) {
    if (-not (Test-Path (Join-Path $BinaryRoot $name) -PathType Leaf)) { throw "missing release binary: $name" }
}
python (Join-Path $Repo "scripts\audit_release.py") $BinaryRoot
if ($LASTEXITCODE -ne 0) { throw "release binary audit failed" }

Remove-Item -Recurse -Force $Stage -ErrorAction SilentlyContinue
Remove-Item -Force $Zip,$Sha -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path (Join-Path $Stage "bin"),(Join-Path $Stage "runner"),(Join-Path $Stage "scripts") | Out-Null
foreach ($name in $Required) { Copy-Item -Force (Join-Path $BinaryRoot $name) (Join-Path $Stage "bin\$name") }
foreach ($name in @("README.md","LICENSE","PRIVACY.md","SECURITY.md","CONTRIBUTING.md","config.example.toml","nvidia-models.example.toml")) {
    if (Test-Path (Join-Path $Repo $name)) { Copy-Item -Force (Join-Path $Repo $name) (Join-Path $Stage $name) }
}
Copy-Item -Recurse -Force (Join-Path $Repo "browser-extension") (Join-Path $Stage "browser-extension")
Copy-Item -Recurse -Force (Join-Path $Repo "docs") (Join-Path $Stage "docs")
Copy-Item -Recurse -Force (Join-Path $Repo "integrations") (Join-Path $Stage "integrations")
Copy-Item -Recurse -Force (Join-Path $Repo "chrome-store") (Join-Path $Stage "chrome-store")
Copy-Item -Recurse -Force (Join-Path $Repo "runner\src") (Join-Path $Stage "runner\src")
Copy-Item -Force (Join-Path $Repo "runner\chatgpt-model-policy.json") (Join-Path $Stage "runner\chatgpt-model-policy.json")
foreach ($name in @("install-windows.ps1","doctor-windows.ps1","uninstall-windows.ps1","audit_public.py","audit_release.py","package-chrome-store.py","package-chrome-store-bootstrap.py","validate-chrome-store.py","set-chrome-store-key.py")) {
    Copy-Item -Force (Join-Path $Repo "scripts\$name") (Join-Path $Stage "scripts\$name")
}

Compress-Archive -Path (Join-Path $Stage "*") -DestinationPath $Zip -CompressionLevel Optimal
$Hash = (Get-FileHash $Zip -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText($Sha, "$Hash  $([System.IO.Path]::GetFileName($Zip))`n", (New-Object System.Text.UTF8Encoding($false)))
Write-Host "Package: $Zip"
Write-Host "SHA256: $Hash"

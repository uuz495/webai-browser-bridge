param(
    [switch]$BuildRelease,
    [switch]$SkipNativeRegistration,
    [switch]$SkipPathUpdate,
    [string]$BinaryRoot = "",
    [string]$InstallRoot = (Join-Path $env:LOCALAPPDATA "WebAIBrowserBridge"),
    [string]$StateRoot = (Join-Path $HOME ".webai-dispatch")
)

$ErrorActionPreference = "Stop"
$DevExtensionId = "oglpfnmmebpfejpldjfjnkhhiebjcdfi"
$NativeHostName = "com.webai.dispatch"
$Repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$StoreExtensionIdPath = Join-Path $Repo "chrome-store\store-extension-id.txt"
$ExtensionIds = @($DevExtensionId)
if (Test-Path -LiteralPath $StoreExtensionIdPath -PathType Leaf) {
    $StoreExtensionId = (Get-Content -LiteralPath $StoreExtensionIdPath -Raw).Trim()
    if ($StoreExtensionId -notmatch '^[a-p]{32}$') { throw "Invalid Chrome Web Store extension ID in $StoreExtensionIdPath" }
    if ($StoreExtensionId -ne $DevExtensionId) { $ExtensionIds += $StoreExtensionId }
}
$DefaultStateRoot = Join-Path $HOME ".webai-dispatch"
$ResolvedStateRoot = [System.IO.Path]::GetFullPath($StateRoot)
$ResolvedDefaultStateRoot = [System.IO.Path]::GetFullPath($DefaultStateRoot)
if (-not $SkipNativeRegistration -and -not $ResolvedStateRoot.Equals($ResolvedDefaultStateRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "A custom -StateRoot requires -SkipNativeRegistration. Chrome launches the Native Messaging host independently and cannot inherit the installer's temporary bridge-directory environment."
}
$StateRoot = $ResolvedStateRoot
$BinDir = Join-Path $InstallRoot "bin"
$RunnerDir = Join-Path $StateRoot "bin\runner"
$ConfigPath = Join-Path $StateRoot "config.toml"
$BridgeDir = Join-Path $StateRoot "extension-bridge"
$NativeDir = Join-Path $StateRoot "native-messaging"

function Fail([string]$Message) { throw $Message }
function ToToml([string]$Path) { return ($Path -replace '\\','/') }
function Add-UserPath([string]$Path) {
    $normalized = $Path.TrimEnd('\')
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $items = @($userPath -split ';' | Where-Object { $_ })
    if (-not ($items | Where-Object { $_.TrimEnd('\') -ieq $normalized })) {
        [Environment]::SetEnvironmentVariable("Path", (@($items) + $Path) -join ';', "User")
    }
    if (-not (($env:PATH -split ';') | Where-Object { $_.TrimEnd('\') -ieq $normalized })) {
        $env:PATH = "$Path;$env:PATH"
    }
}

$node = Get-Command node -ErrorAction SilentlyContinue
if (-not $node) { Fail "Node.js 24+ is required." }
$nodeVersion = (& $node.Source --version).TrimStart('v').Split('.')[0]
if ([int]$nodeVersion -lt 24) { Fail "Node.js 24+ is required; found $(& $node.Source --version)." }

$required = @(
    "webai.exe", "webai-ask.exe", "webai-research.exe", "webai-implement.exe",
    "webai-inspect.exe", "webai-apply.exe", "webai-native-host.exe",
    "webai-dispatch-core.exe", "webai-gate.exe"
)
function Test-BinarySet([string]$Root) {
    if (-not $Root -or -not (Test-Path -LiteralPath $Root -PathType Container)) { return $false }
    foreach ($name in $required) {
        if (-not (Test-Path -LiteralPath (Join-Path $Root $name) -PathType Leaf)) { return $false }
    }
    return $true
}

$SourceTargetRoot = Join-Path $Repo "target\release"
$BundleBinRoot = Join-Path $Repo "bin"
if ($BinaryRoot) {
    $TargetRoot = [System.IO.Path]::GetFullPath($BinaryRoot)
} elseif (-not $BuildRelease -and (Test-BinarySet $BundleBinRoot)) {
    $TargetRoot = $BundleBinRoot
} else {
    $TargetRoot = $SourceTargetRoot
}

$needBuild = $BuildRelease -or -not (Test-BinarySet $TargetRoot)
if ($needBuild) {
    if ($BinaryRoot) { Fail "-BinaryRoot does not contain the complete WebAI Windows binary set: $TargetRoot" }
    $cargo = Get-Command cargo -ErrorAction SilentlyContinue
    if (-not $cargo) { Fail "Rust/cargo is required for a source build. Use a prebuilt release bundle with bin\ or install Rust." }
    Push-Location $Repo
    try {
        & $cargo.Source build --release --workspace
        if ($LASTEXITCODE -ne 0) { Fail "cargo release build failed" }
    } finally { Pop-Location }
    $TargetRoot = $SourceTargetRoot
    if (-not (Test-BinarySet $TargetRoot)) { Fail "source build completed without the required binary set: $TargetRoot" }
}

New-Item -ItemType Directory -Force -Path $InstallRoot,$BinDir,$StateRoot,$RunnerDir,$BridgeDir,$NativeDir | Out-Null
foreach ($name in $required) {
    $src = Join-Path $TargetRoot $name
    if (-not (Test-Path $src -PathType Leaf)) { Fail "missing release binary: $src" }
    Copy-Item -Force $src (Join-Path $BinDir $name)
}

# Install only runtime runner source; extension transport does not need Playwright.
Remove-Item -Recurse -Force $RunnerDir -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $RunnerDir | Out-Null
Copy-Item -Recurse -Force (Join-Path $Repo "runner\src") $RunnerDir
Copy-Item -Force (Join-Path $Repo "runner\chatgpt-model-policy.json") $RunnerDir

$nodePath = ToToml $node.Source
$runnerPath = ToToml (Join-Path $RunnerDir "src\extension-cli.ts")
$gatePath = ToToml (Join-Path $BinDir "webai-gate.exe")
$dbPath = ToToml (Join-Path $StateRoot "webai-dispatch.sqlite3")
$runsPath = ToToml (Join-Path $StateRoot "runs")
$archivePath = ToToml (Join-Path $StateRoot "archive")
$downloadsPath = ToToml (Join-Path $StateRoot "downloads")
$authTokenPath = ToToml (Join-Path $StateRoot "auth-token")
$operatorTokenPath = ToToml (Join-Path $StateRoot "operator-token")
$serviceTokenPath = ToToml (Join-Path $StateRoot "service-token")
$signingKeyPath = ToToml (Join-Path $StateRoot "lease-signing-key")
$workflowPath = ToToml (Join-Path $StateRoot "workflows")
$config = @"
[server]
host = "127.0.0.1"
port = 8765
auth_token_file = "$authTokenPath"
operator_token_file = "$operatorTokenPath"
service_token_file = "$serviceTokenPath"
signing_key_file = "$signingKeyPath"

[storage]
db_path = "$dbPath"
runtime_dir = "$runsPath"
archive_dir = "$archivePath"
downloads_dir = "$downloadsPath"

[limits]
active_web = 10
active_nvidia = 1

[queue]
backlog_spacing_seconds = 0

[workflow]
enforce = false
auto_manage = true
dir = "$workflowPath"

[runner]
chatgpt_engine = "rust_ts"
gemini_engine = "python"
node_path = "$nodePath"
ts_runner_script = "$runnerPath"
gate_bin = "$gatePath"

[retention]
finished_keep = 50
finished_ttl_hours = 48
error_ttl_hours = 168
sweep_interval_seconds = 300
recovery_stale_minutes = 30
tab_reclaim_minutes = 30
tab_followup_grace_minutes = 180
orphan_tab_sweep_enabled = false


[providers]
upload_secret_detection_enabled = true
chatgpt_poll_seconds = 1
chatgpt_max_wait_minutes = 155
chatgpt_runner_think_stall_seconds = 4500
chatgpt_runner_timeout_minutes = 150
chatgpt_runner_max_model_retries = 3
chatgpt_retry_min_seconds = 600
"@
[System.IO.File]::WriteAllText($ConfigPath, $config, (New-Object System.Text.UTF8Encoding($false)))

# Register the production Native Messaging protocol against the stable public extension ID.
$nativeHost = (Resolve-Path (Join-Path $BinDir "webai-native-host.exe")).Path
$manifestPath = Join-Path $NativeDir "$NativeHostName.json"
$manifest = [ordered]@{
    name = $NativeHostName
    description = "Native task bridge for WebAI Browser Bridge"
    path = $nativeHost
    type = "stdio"
    allowed_origins = @($ExtensionIds | ForEach-Object { "chrome-extension://$_/" })
}
[System.IO.File]::WriteAllText($manifestPath, ($manifest | ConvertTo-Json -Depth 4), (New-Object System.Text.UTF8Encoding($false)))
if (-not $SkipNativeRegistration) {
    $reg = "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$NativeHostName"
    New-Item -Path $reg -Force | Out-Null
    Set-Item -Path $reg -Value $manifestPath
}

# Generic command shims. They start the local Core on demand and never use a private supervisor.
$stateLiteral = $StateRoot.Replace("'", "''")
$configLiteral = $ConfigPath.Replace("'", "''")
$bridgeLiteral = $BridgeDir.Replace("'", "''")
$helper = @'
param(
  [Parameter(Mandatory=$true,Position=0)][string]$Command,
  [Parameter(ValueFromRemainingArguments=$true)][string[]]$RemainingArgs
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$env:WEBAI_DISPATCH_CONFIG = '__CONFIG_PATH__'
$env:WEBAI_EXTENSION_BRIDGE_DIR = '__BRIDGE_PATH__'
$core = Join-Path $root "webai-dispatch-core.exe"
$exe = Join-Path $root ($Command + ".exe")
if (-not (Test-Path $exe)) { throw "WebAI command is not installed: $Command" }
function Healthy {
  try { return (Invoke-WebRequest -UseBasicParsing -TimeoutSec 1 "http://127.0.0.1:8765/healthz").StatusCode -eq 200 } catch { return $false }
}
if ($Command -ne "webai-inspect" -and -not (Healthy)) {
  if (-not (Test-Path $core)) { throw "WebAI Core is not installed" }
  Start-Process -FilePath $core -WindowStyle Hidden | Out-Null
  $ready = $false
  foreach($i in 1..40) { if (Healthy) { $ready=$true; break }; Start-Sleep -Milliseconds 250 }
  if (-not $ready) { throw "WebAI Core did not become healthy on 127.0.0.1:8765" }
}
& $exe @RemainingArgs
exit $LASTEXITCODE
'@
$helper = $helper.Replace('__CONFIG_PATH__', $configLiteral).Replace('__BRIDGE_PATH__', $bridgeLiteral)
[System.IO.File]::WriteAllText((Join-Path $BinDir "webai-command.ps1"), $helper, (New-Object System.Text.UTF8Encoding($true)))
foreach ($command in @("webai","webai-ask","webai-research","webai-implement","webai-inspect")) {
    $shim = "@echo off

powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"%~dp0webai-command.ps1`" $command %*

exit /b %ERRORLEVEL%

"
    [System.IO.File]::WriteAllText((Join-Path $BinDir "$command.cmd"), $shim, [System.Text.Encoding]::ASCII)
}
if (-not $SkipPathUpdate) { Add-UserPath $BinDir }

Write-Host "Installed WebAI production-parity CLI."
Write-Host "CLI: $BinDir\webai.cmd"
Write-Host "Config: $ConfigPath"
Write-Host "Extension: $(Join-Path $Repo 'browser-extension')"
Write-Host "Development extension ID: $DevExtensionId"

if ($StoreExtensionId) { Write-Host "Chrome Web Store extension ID: $StoreExtensionId" }
if ($SkipNativeRegistration) { Write-Host "Native Messaging registration was skipped by request." }
if ($SkipPathUpdate) { Write-Host "User PATH modification was skipped by request." }
if ($StoreExtensionId) {
    Write-Host "Next: install the reviewed Chrome Web Store item (ID: $StoreExtensionId)."
    Write-Host "For development only, Load unpacked still uses ID: $DevExtensionId."
} else {
    Write-Host "Next: chrome://extensions -> Developer mode -> Load unpacked -> browser-extension"
}
Write-Host "Then open the extension popup, review the local-data disclosure, grant consent, enroll this Chrome profile, enable the automatic bridge, and run scripts\doctor-windows.ps1."

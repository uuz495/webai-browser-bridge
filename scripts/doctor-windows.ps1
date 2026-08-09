param([string]$StateRoot = (Join-Path $HOME ".webai-dispatch"))
$ErrorActionPreference = "Stop"
$DevExtensionId = "oglpfnmmebpfejpldjfjnkhhiebjcdfi"
$NativeHostName = "com.webai.dispatch"
$Repo = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot ".."))
$StoreExtensionIdPath = Join-Path $Repo "chrome-store\store-extension-id.txt"
$ExtensionIds = @($DevExtensionId)
$StoreExtensionId = $null
if (Test-Path -LiteralPath $StoreExtensionIdPath -PathType Leaf) {
    $StoreExtensionId = (Get-Content -LiteralPath $StoreExtensionIdPath -Raw).Trim()
    if ($StoreExtensionId -notmatch '^[a-p]{32}$') { throw "Invalid Chrome Web Store extension ID in $StoreExtensionIdPath" }
    if ($StoreExtensionId -ne $DevExtensionId) { $ExtensionIds += $StoreExtensionId }
}
$config = Join-Path $StateRoot "config.toml"
$bridge = Join-Path $StateRoot "extension-bridge"
$reg = "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$NativeHostName"
$health = $false
try { $health = (Invoke-WebRequest -UseBasicParsing -TimeoutSec 1 "http://127.0.0.1:8765/healthz").StatusCode -eq 200 } catch {}
$workers = 0
$workersDir = Join-Path $bridge "workers"
if (Test-Path $workersDir) { $workers = @(Get-ChildItem -File $workersDir -Filter '*.json' -ErrorAction SilentlyContinue).Count }
$nativeState = "MISSING"
if (Test-Path $reg) {
    $nativeState = "REGISTERED"
    try {
        $manifestPath = (Get-Item $reg).GetValue("")
        $nativeManifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
        $missingOrigins = @($ExtensionIds | Where-Object { $nativeManifest.allowed_origins -notcontains "chrome-extension://$_/" })
        if ($missingOrigins.Count -gt 0) { $nativeState = "ID MISMATCH" }
    } catch { $nativeState = "INVALID MANIFEST" }
}
Write-Host ("Config                   " + $(if(Test-Path $config){"OK"}else{"MISSING"}))
Write-Host ("Core health              " + $(if($health){"OK"}else{"NOT RUNNING"}))
Write-Host "Native Messaging         $nativeState"
Write-Host "Development extension ID $DevExtensionId"
if ($StoreExtensionId) { Write-Host "Chrome Web Store ID       $StoreExtensionId" }
Write-Host "Enrolled worker records  $workers"
if ($workers -eq 0) { Write-Host "Next: install the Store item or load the unpacked development extension, open its popup, grant consent, enroll the current Chrome profile, and enable the automatic bridge." }

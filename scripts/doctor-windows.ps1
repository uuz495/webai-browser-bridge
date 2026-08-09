param([string]$StateRoot = (Join-Path $HOME ".webai-dispatch"))
$ErrorActionPreference = "Stop"
$ExtensionId = "oglpfnmmebpfejpldjfjnkhhiebjcdfi"
$NativeHostName = "com.webai.dispatch"
$config = Join-Path $StateRoot "config.toml"
$bridge = Join-Path $StateRoot "extension-bridge"
$reg = "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$NativeHostName"
$health = $false
try { $health = (Invoke-WebRequest -UseBasicParsing -TimeoutSec 1 "http://127.0.0.1:8765/healthz").StatusCode -eq 200 } catch {}
$workers = 0
$workersDir = Join-Path $bridge "workers"
if (Test-Path $workersDir) { $workers = @(Get-ChildItem -File $workersDir -Filter '*.json' -ErrorAction SilentlyContinue).Count }
Write-Host ("Config                   " + $(if(Test-Path $config){"OK"}else{"MISSING"}))
Write-Host ("Core health              " + $(if($health){"OK"}else{"NOT RUNNING"}))
Write-Host ("Native Messaging         " + $(if(Test-Path $reg){"REGISTERED"}else{"MISSING"}))
Write-Host "Extension ID             $ExtensionId"
Write-Host "Enrolled worker records  $workers"
if ($workers -eq 0) { Write-Host "Next: load the extension, open its popup, enroll the current Chrome profile, and enable the automatic bridge." }

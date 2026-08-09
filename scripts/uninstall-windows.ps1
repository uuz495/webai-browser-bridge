param(
  [string]$InstallRoot = (Join-Path $env:LOCALAPPDATA "WebAIBrowserBridge"),
  [string]$StateRoot = (Join-Path $HOME ".webai-dispatch"),
  [switch]$PurgeState
)
$ErrorActionPreference = "Stop"
$reg = "HKCU:\Software\Google\Chrome\NativeMessagingHosts\com.webai.dispatch"
Remove-Item -LiteralPath $reg -Recurse -Force -ErrorAction SilentlyContinue
Get-Process webai-dispatch-core -ErrorAction SilentlyContinue | ForEach-Object { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue }
Remove-Item -Recurse -Force $InstallRoot -ErrorAction SilentlyContinue
if ($PurgeState) { Remove-Item -Recurse -Force $StateRoot -ErrorAction SilentlyContinue }
Write-Host "WebAI Browser Bridge binaries and Native Messaging registration removed."
if (-not $PurgeState) { Write-Host "State preserved at $StateRoot (use -PurgeState to remove it)." }

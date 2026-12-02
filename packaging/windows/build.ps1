$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $Root
cargo build --release -p nimbus
$Out = Join-Path $Root "target\windows"
New-Item -ItemType Directory -Force $Out | Out-Null
Copy-Item "target\release\nimbus.exe" (Join-Path $Out "nimbus.exe") -Force
$Zip = Join-Path $Out "nimbus-windows-x86_64.zip"
Compress-Archive -Path (Join-Path $Out "nimbus.exe") -DestinationPath $Zip -Force
$Hash = (Get-FileHash $Zip -Algorithm SHA256).Hash.ToLower()
"$Hash  nimbus-windows-x86_64.zip" | Set-Content (Join-Path $Out "SHA256SUMS")
Write-Host "Built $Zip"

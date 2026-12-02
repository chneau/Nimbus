param([string]$Tag)
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $Root
$Version = (Select-String -Path "Cargo.toml" -Pattern '^version = "([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value
if (-not $Tag) { $Tag = "v$Version-windows" }
& (Join-Path $PSScriptRoot "build.ps1")
$Out = Join-Path $Root "target\windows"
$Zip = Join-Path $Out "nimbus-windows-x86_64.zip"
$Sums = Join-Path $Out "SHA256SUMS"
gh release create $Tag $Zip $Sums --target (git rev-parse HEAD) --title "Nimbus $Version (Windows)" --generate-notes

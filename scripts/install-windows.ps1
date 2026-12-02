$ErrorActionPreference = "Stop"
$Repo = "chneau/nimbus"
$Asset = "nimbus-windows-x86_64.zip"
$Release = (Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases?per_page=30" -Headers @{ "User-Agent" = "nimbus-installer" } | Where-Object { $_.assets.name -contains $Asset } | Select-Object -First 1)
if (-not $Release) { throw "No Windows release found." }
$ZipAsset = $Release.assets | Where-Object { $_.name -eq $Asset } | Select-Object -First 1
$SumsAsset = $Release.assets | Where-Object { $_.name -eq "SHA256SUMS" } | Select-Object -First 1
if (-not $SumsAsset) { throw "Release has no SHA256SUMS." }
$Tmp = Join-Path $env:TEMP ("nimbus-" + [guid]::NewGuid())
New-Item -ItemType Directory -Force $Tmp | Out-Null
try {
    $Zip = Join-Path $Tmp $Asset
    $Sums = Join-Path $Tmp "SHA256SUMS"
    Invoke-WebRequest -UseBasicParsing -Uri $ZipAsset.browser_download_url -OutFile $Zip
    Invoke-WebRequest -UseBasicParsing -Uri $SumsAsset.browser_download_url -OutFile $Sums
    $Line = Get-Content $Sums | Where-Object { $_ -match "\s$([regex]::Escape($Asset))$" } | Select-Object -First 1
    if (-not $Line) { throw "SHA256SUMS has no entry for $Asset." }
    $Expected = ($Line -split "\s+")[0].ToLower()
    $Actual = (Get-FileHash $Zip -Algorithm SHA256).Hash.ToLower()
    if ($Actual -ne $Expected) { throw "Checksum verification failed." }
    $Extract = Join-Path $Tmp "extract"
    Expand-Archive -Path $Zip -DestinationPath $Extract -Force
    $Dest = Join-Path $env:LOCALAPPDATA "Nimbus"
    New-Item -ItemType Directory -Force $Dest | Out-Null
    Copy-Item (Join-Path $Extract "nimbus.exe") (Join-Path $Dest "nimbus.exe") -Force
    $StartMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
    New-Item -ItemType Directory -Force $StartMenu | Out-Null
    $Shell = New-Object -ComObject WScript.Shell
    $Link = $Shell.CreateShortcut((Join-Path $StartMenu "Nimbus.lnk"))
    $Link.TargetPath = Join-Path $Dest "nimbus.exe"
    $Link.WorkingDirectory = $Dest
    $Link.Save()
    Write-Host "Installed $(Join-Path $Dest 'nimbus.exe')"
}
finally {
    Remove-Item $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}

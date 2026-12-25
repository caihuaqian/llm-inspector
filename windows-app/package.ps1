# 构建并打包 LLM Inspector Windows x64 发行产物（图形安装包 .exe + 免安装绿色包 .zip）
param(
    [string]$Version = "0.32.0",
    [string]$WinDivertDir = "C:\work\windivert",
    [string]$NsisDir = "C:\work\nsis",
    [string]$OutDir = "C:\work\dist-win",
    [switch]$SkipCargoBuild
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

if (-not $SkipCargoBuild) {
    Write-Host "==> [1/4] Building Windows x64 release binaries..."
    $env:WINDIVERT_PATH = $WinDivertDir
    & "$env:USERPROFILE\.cargo\bin\cargo.exe" build --release -p llm-inspector-capture-windows -p inspector-cli
    if ($LASTEXITCODE -ne 0) { throw "workspace release build failed ($LASTEXITCODE)" }
    & "$env:USERPROFILE\.cargo\bin\cargo.exe" build --release --features tauri/custom-protocol --manifest-path "$repoRoot\ui\src-tauri\Cargo.toml"
    if ($LASTEXITCODE -ne 0) { throw "tauri release build failed ($LASTEXITCODE)" }
}

Write-Host "==> [2/4] Staging release bundle..."
$stageRoot = Join-Path $OutDir "stage\LLM-Inspector-$Version-windows-x64"
if (Test-Path (Join-Path $OutDir 'stage')) {
    Remove-Item -Recurse -Force (Join-Path $OutDir 'stage')
}
New-Item -Force -ItemType Directory $stageRoot | Out-Null
New-Item -Force -ItemType Directory $OutDir | Out-Null

Copy-Item -Force "$repoRoot\ui\src-tauri\target\release\llm-inspector-ui.exe" (Join-Path $stageRoot 'LLM Inspector.exe')
Copy-Item -Force "$repoRoot\target\release\lis-capture-windows.exe" (Join-Path $stageRoot 'lis-capture-windows.exe')
Copy-Item -Force "$repoRoot\target\release\llm-inspector.exe" (Join-Path $stageRoot 'llm-inspector.exe')
Copy-Item -Force (Join-Path $WinDivertDir 'WinDivert.dll') (Join-Path $stageRoot 'WinDivert.dll')
Copy-Item -Force (Join-Path $WinDivertDir 'WinDivert64.sys') (Join-Path $stageRoot 'WinDivert64.sys')
Copy-Item -Force (Join-Path $WinDivertDir 'LICENSE') (Join-Path $stageRoot 'WinDivert-LICENSE.txt')
Copy-Item -Force "$repoRoot\LICENSE" (Join-Path $stageRoot 'LICENSE')

# Write README-Windows.txt with CRLF + UTF-8 BOM so classic Windows Notepad renders Chinese cleanly
$readmeText = Get-Content -Raw "$PSScriptRoot\README-Windows.txt" -Encoding UTF8
$readmeText = $readmeText -replace "`r?`n", "`r`n"
[System.IO.File]::WriteAllText((Join-Path $stageRoot 'README-Windows.txt'), $readmeText, (New-Object System.Text.UTF8Encoding($true)))

Write-Host "==> [3/4] Creating Portable ZIP archive..."
$portableZip = Join-Path $OutDir "LLM-Inspector-$Version-windows-x64-portable.zip"
if (Test-Path $portableZip) { Remove-Item -Force $portableZip }
Compress-Archive -Path $stageRoot -DestinationPath $portableZip -CompressionLevel Optimal

Write-Host "==> [4/4] Building NSIS Graphical Setup EXE..."
$makensis = Get-ChildItem -Recurse $NsisDir -Filter 'makensis.exe' -EA 0 | Select-Object -First 1
if (-not $makensis) {
    Write-Host "  Downloading official Tauri NSIS 3 portable toolchain to $NsisDir..."
    New-Item -Force -ItemType Directory $NsisDir | Out-Null
    $nsisZip = Join-Path $NsisDir 'nsis-3.zip'
    & C:\Windows\System32\curl.exe --ssl-no-revoke -fSL -x http://127.0.0.1:9674 `
        'https://github.com/tauri-apps/binary-releases/releases/download/nsis-3/nsis-3.zip' -o $nsisZip
    if ($LASTEXITCODE -ne 0) {
        & C:\Windows\System32\curl.exe --ssl-no-revoke -fSL -x http://127.0.0.1:1080 `
            'https://github.com/tauri-apps/binary-releases/releases/download/nsis-3/nsis-3.zip' -o $nsisZip
    }
    Expand-Archive -Path $nsisZip -DestinationPath $NsisDir -Force
    $makensis = Get-ChildItem -Recurse $NsisDir -Filter 'makensis.exe' | Select-Object -First 1
}
if (-not $makensis) { throw "makensis.exe not found in $NsisDir" }

$setupExe = Join-Path $OutDir "LLM-Inspector-$Version-windows-x64-setup.exe"
if (Test-Path $setupExe) { Remove-Item -Force $setupExe }

# NSIS Unicode requires UTF-8 BOM on .nsi script when containing non-ASCII or Chinese LangStrings
$nsiSrc = Get-Content -Raw "$PSScriptRoot\installer.nsi" -Encoding UTF8
$nsiBom = Join-Path $OutDir 'installer-bom.nsi'
# Rewrite relative icon path to absolute path so makensis works from OutDir
$iconAbs = Join-Path $repoRoot 'ui\src-tauri\icons\icon.ico'
$nsiSrc = $nsiSrc.Replace('..\ui\src-tauri\icons\icon.ico', $iconAbs)
[System.IO.File]::WriteAllText($nsiBom, $nsiSrc, (New-Object System.Text.UTF8Encoding($true)))

& $makensis.FullName "/INPUTCHARSET" "UTF8" "/DVERSION=$Version" "/DSTAGE_DIR=$stageRoot" "/DOUT_EXE=$setupExe" $nsiBom
if ($LASTEXITCODE -ne 0) { throw "makensis failed ($LASTEXITCODE)" }
Remove-Item -Force -EA 0 $nsiBom

Write-Host "==> Packaging Complete!"
foreach ($artifact in @($setupExe, $portableZip)) {
    $item = Get-Item $artifact
    $hash = (Get-FileHash -Algorithm SHA256 $artifact).Hash.ToLower()
    $mb = [Math]::Round($item.Length / 1MB, 2)
    Write-Host "  $($item.Name)  (${mb} MB)  SHA256=$hash"
}

<#
Builds target\release\ClearSpeak.msi from target\release\clearspeak.exe and clearspeak-engine.exe (run
`cargo build --release -p clearspeak-app --bins` first) and the same assets the .exe installer ships.

    powershell -ExecutionPolicy Bypass -File app\installer\build-msi.ps1 [-AssetsFrom <other app folder>] [-UtilExt <path>] [-UiExt <path>] [-WithFormModel]

Needs the WiX Toolset 5 (`dotnet tool install --global wix --version 5.0.2`) and its Util extension
(`wix extension add -g WixToolset.Util.wixext/5.0.2`, or pass -UtilExt with the extension's .dll), and its UI extension for
the setup screens (`wix extension add -g WixToolset.UI.wixext/5.0.2`, or -UiExt). Also build the setup-screen checks:
`cargo build --release -p installer-ca` (target\release\installer_ca.dll).
-AssetsFrom: an app folder holding the git-ignored assets (assets\app_models, assets\asr_models, vendor\vcruntime)
when this checkout has none. Missing optional assets are skipped with a warning, as in installer.nsi.
-WithFormModel: also ship assets\form_model (llama-server.exe, its DLLs and one .gguf, ~1.3 GB) as form_model\, the
local model that fills the call form after a call. Without it the form is filled from the patterns only (phone, email,
ZIP, state); the folder can also be copied later to %LOCALAPPDATA%\ClearSpeak\form_model.
#>
param(
    [string]$AssetsFrom = "",
    [string]$UtilExt = "WixToolset.Util.wixext",
    [string]$UiExt = "WixToolset.UI.wixext",
    [string]$Wix = "wix",
    [switch]$WithFormModel,
    # A form_model folder elsewhere (llama-server.exe, its DLLs, one .gguf), for -WithFormModel.
    [string]$FormModelFrom = "",
    # The MSI's file name in target\release (default ClearSpeak.msi).
    [string]$OutName = "ClearSpeak.msi"
)
$ErrorActionPreference = "Stop"
$app = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$root = (Resolve-Path (Join-Path $app "..")).Path
$release = Join-Path $root "target\release"
$stage = Join-Path $root "target\msi-staging"

$version = (Select-String -Path (Join-Path $root "Cargo.toml") -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "Workspace version '$version' is not x.y.z (MSI needs numbers only)." }

function Find-Asset([string]$rel) {
    foreach ($base in @($app, $AssetsFrom)) { if ($base -and (Test-Path (Join-Path $base $rel))) { return (Join-Path $base $rel) } }
    return $null
}
function Add-File([string]$src, [string]$destRel, [switch]$Optional) {
    if (-not $src -or -not (Test-Path $src)) {
        if ($Optional) { Write-Warning "Skipping missing $destRel"; return }
        throw "Missing required file for $destRel"
    }
    $dst = Join-Path $stage $destRel
    New-Item -ItemType Directory -Force (Split-Path $dst) | Out-Null
    Copy-Item -Force $src $dst
}

if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force $stage | Out-Null

Add-File (Join-Path $release "clearspeak.exe") "clearspeak.exe"
Add-File (Join-Path $release "clearspeak-engine.exe") "clearspeak-engine.exe"
Add-File (Find-Asset "assets\weya_nc.dll") "weya_nc.dll"
Add-File (Find-Asset "assets\weya_nc.dll") "weya_nc_speaker.dll"
Add-File (Find-Asset "assets\onnxruntime.dll") "onnxruntime.dll"
Add-File (Find-Asset "assets\advanced_dfnet16k_model_best_onnx.tar.gz") "advanced_dfnet16k_model_best_onnx.tar.gz"
Add-File (Find-Asset "assets\bpo_v1_onnx.tar.gz") "bpo_v1_onnx.tar.gz"
$vc = Find-Asset "vendor\vcruntime"
if ($vc) { Get-ChildItem $vc -Filter *.dll | ForEach-Object { Add-File $_.FullName $_.Name } } else { Write-Warning "No vendor\vcruntime: the Visual C++ runtime is not bundled" }
# Accent (acc_conv): the `outbound` model folder, bvc\ included. No voice models: the accent keeps the agent's voice.
foreach ($f in @("FrameProcessorCfg.json", "mel2ppg.ort", "mel2ppg_first.ort", "wav2emb.ort", "ppg2wav.ort",
                 "bvc\FrameProcessorCfg.json", "bvc\bvc_wb_inbound_7M_cmpr_2.ort")) {
    Add-File (Find-Asset "assets\app_models\$f") "app_models\$f" -Optional
}
foreach ($f in @("fast_conformer_with_laughter_MatMul_qu8.ort", "vocab.txt")) { Add-File (Find-Asset "assets\asr_models\$f") "asr_models\$f" -Optional }
if ($WithFormModel) {
    $fm = if ($FormModelFrom) { $FormModelFrom } else { Find-Asset "assets\form_model" }
    if (-not $fm -or -not (Get-ChildItem $fm -Filter *.gguf)) { throw "-WithFormModel: no assets\form_model with a .gguf" }
    Get-ChildItem $fm -File | ForEach-Object { Add-File $_.FullName ("form_model\" + $_.Name) }
}

$out = Join-Path $release $OutName
# A new product code on every build: with the same code (WiX derived it from the package, so two builds of the same
# version shared it) Windows treats the new MSI as "change the installed copy" and never replaces the files.
$productCode = "{" + [guid]::NewGuid().ToString().ToUpper() + "}"
$updater = Join-Path $release "clearspeak-updater.exe"
if (-not (Test-Path $updater)) { throw "Build clearspeak-updater.exe first (cargo build --release -p clearspeak-app --bins)." }
$caDll = Join-Path $release "installer_ca.dll"
if (-not (Test-Path $caDll)) { throw "Build installer_ca.dll first (cargo build --release -p installer-ca)." }
& $Wix build -arch x64 -ext $UtilExt -ext $UiExt -d "CaDll=$caDll" -d "Version=$version" -d "ProductCode=$productCode" -d "Updater=$updater" -d "Payload=$stage" -d "AppDir=$app" -o $out (Join-Path $PSScriptRoot "ClearSpeak.wxs")
if ($LASTEXITCODE -ne 0) { throw "wix build failed" }
Remove-Item -Force (Join-Path $release "ClearSpeak.wixpdb") -ErrorAction SilentlyContinue
$mb = [math]::Round((Get-Item $out).Length / 1MB)
Write-Host "Built $out ($mb MB, version $version)"

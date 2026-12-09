<#
Makes ClearSpeak-Setup.exe for agents: target\release\clearspeak-setup.exe with the MSI attached to its end
(crates/setup-exe). Build it first: cargo build --release -p setup-exe

    powershell -ExecutionPolicy Bypass -File app\installer\make-setup-exe.ps1 -Msi <file.msi> [-Out <file.exe>]

The exe asks for administrator rights before anything runs, repairs the TEMP folder access Windows Installer needs,
then runs the MSI with its normal setup screens and a log in C:\ProgramData\ClearSpeak (against error 2503 / 2502).
Arguments given to the exe go to msiexec, e.g.  ClearSpeak-Setup.exe /qn SERVER=https://... ENROLL=CSE1-...
#>
param([Parameter(Mandatory = $true)][string]$Msi, [string]$Out = "")
$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$stub = Join-Path $root "target\release\clearspeak-setup.exe"
if (-not (Test-Path $stub)) { throw "Build it first: cargo build --release -p setup-exe" }
$Msi = (Resolve-Path $Msi).Path
if (-not $Out) { $Out = [IO.Path]::ChangeExtension($Msi, $null).TrimEnd('.') + "-Setup.exe" }
Copy-Item -Force $stub $Out
$dst = [IO.File]::Open($Out, [IO.FileMode]::Append, [IO.FileAccess]::Write)
try {
    $src = [IO.File]::OpenRead($Msi)
    try { $src.CopyTo($dst, 4MB); $len = $src.Length } finally { $src.Dispose() }
    $dst.Write([BitConverter]::GetBytes([uint64]$len), 0, 8)
    $magic = [Text.Encoding]::ASCII.GetBytes("CSSETUP1")
    $dst.Write($magic, 0, 8)
} finally { $dst.Dispose() }
$mb = [math]::Round((Get-Item $Out).Length / 1MB)
Write-Host "Built $Out ($mb MB)"

<#
Installs ClearSpeak from the MSI next to this script, the way Windows Installer needs it:

  1. Asks for administrator rights first (a yes on the Windows prompt). Started without them, Windows Installer can
     fail near the end with error 2503 or 2502 ("unexpected error ... with this package").
  2. Gives SYSTEM and Administrators access to the Windows and user TEMP folders again when a cleaner, an antivirus
     or a policy took it away (the other usual cause of 2502/2503). Only adds access; removes nothing.
  3. Runs the MSI with its normal setup screens and writes a full log to
     C:\ProgramData\ClearSpeak\install-<date-time>.log, so a failure can be traced.

Double-click Install-ClearSpeak.cmd, or:  powershell -ExecutionPolicy Bypass -File Install-ClearSpeak.ps1 [-Msi <file>]
#>
param([string]$Msi = "", [string]$UserTemp = "", [switch]$Elevated)
$ErrorActionPreference = "Stop"
$here = Split-Path -Parent $MyInvocation.MyCommand.Path

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) {
    if ($Elevated) { Write-Host "Administrator rights were not given. Setup stopped."; Read-Host "Press Enter to close"; exit 1 }
    $argList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$PSCommandPath`"", "-Elevated")
    if ($Msi) { $argList += @("-Msi", "`"$Msi`"") }
    # The user's own TEMP folder, so the elevated copy can fix it too (it may run as another account).
    $argList += @("-UserTemp", "`"$env:TEMP`"")
    try { Start-Process powershell -Verb RunAs -ArgumentList $argList } catch { Write-Host "Setup needs administrator rights: click Yes on the Windows prompt."; Read-Host "Press Enter to close"; exit 1 }
    exit 0
}

# Which MSI.
if (-not $Msi) {
    $found = @(Get-ChildItem $here -Filter "ClearSpeak-*.msi" | Sort-Object Name)
    if ($found.Count -eq 0) { Write-Host "No ClearSpeak-*.msi next to this script."; Read-Host "Press Enter to close"; exit 1 }
    if ($found.Count -eq 1) {
        $Msi = $found[0].FullName
    } else {
        Write-Host "Which one?"
        for ($i = 0; $i -lt $found.Count; $i++) { Write-Host ("  {0}. {1}  ({2:N0} MB)" -f ($i + 1), $found[$i].Name, ($found[$i].Length / 1MB)) }
        $pick = Read-Host "Number"
        $n = 0
        if (-not [int]::TryParse($pick, [ref]$n) -or $n -lt 1 -or $n -gt $found.Count) { Write-Host "No such number."; Read-Host "Press Enter to close"; exit 1 }
        $Msi = $found[$n - 1].FullName
    }
}
$Msi = (Resolve-Path $Msi).Path

# The TEMP folders Windows Installer works in: SYSTEM and Administrators need full access (inherited by new files).
$temps = @("$env:windir\Temp", $env:TEMP, $UserTemp) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -Unique
foreach ($t in $temps) {
    & icacls "$t" /grant "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" /Q | Out-Null
}

$logDir = Join-Path $env:ProgramData "ClearSpeak"
New-Item -ItemType Directory -Force $logDir | Out-Null
$log = Join-Path $logDir ("install-" + (Get-Date -Format "yyyyMMdd-HHmmss") + ".log")
Write-Host "Installing $(Split-Path -Leaf $Msi) ..."
Write-Host "Log: $log"
$p = Start-Process msiexec.exe -ArgumentList @("/i", "`"$Msi`"", "/L*v", "`"$log`"") -Wait -PassThru
switch ($p.ExitCode) {
    0 { Write-Host "ClearSpeak is installed." }
    3010 { Write-Host "ClearSpeak is installed. Restart the PC to finish." }
    1602 { Write-Host "Setup was cancelled." }
    default {
        Write-Host "Setup failed (code $($p.ExitCode)). Send this log file to support:"
        Write-Host "  $log"
        # The lines just before the failure, to read without opening the log.
        Select-String -Path $log -Pattern "Return value 3", "Error 25", "error code", "CustomAction .* returned actual error" -Context 6, 0 |
            Select-Object -First 3 | ForEach-Object { $_.Context.PreContext + $_.Line } | Write-Host
    }
}
Read-Host "Press Enter to close"
exit $p.ExitCode

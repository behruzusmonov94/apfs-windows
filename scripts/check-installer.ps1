# Checks the installer on a computer without WinFsp: install, use, update, uninstall.
# Usage (as Administrator): check-installer.ps1 -Setup setup.exe -Vhd disk.vhd
# The VHD must contain the test image made by make-test-image.sh.
param([Parameter(Mandatory)] [string] $Setup, [Parameter(Mandatory)] [string] $Vhd)
$ErrorActionPreference = 'Stop'
$Setup = (Resolve-Path $Setup).Path
$Vhd = (Resolve-Path $Vhd).Path
$app = "$env:ProgramFiles\APFS for Windows"
$winfsp = "${env:ProgramFiles(x86)}\WinFsp\bin\winfsp-x64.dll"

function Get-RawPath {
    $key = (Get-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment')
    return "$($key.GetValueKind('Path')) $($key.GetValue('Path', '', 'DoNotExpandEnvironmentNames'))"
}

function Test-RawPath($wanted) {
    $found = Get-RawPath
    if ($found -eq $wanted) { return }
    foreach ($p in $wanted, $found) { Write-Host "$($p.Length) characters: $($p.Substring(0, 40)) ... $($p.Substring($p.Length - 80))" }
    throw 'Path is not as expected (wanted, found)'
}

function Install {
    $p = Start-Process $Setup '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /LOG=setup.log' -Wait -PassThru
    if ($p.ExitCode -ne 0) { Get-Content setup.log | Write-Host; throw "setup ended with $($p.ExitCode)" }
    if ((Get-Service ApfsAuto).Status -ne 'Running') { throw 'the service does not run' }
}

function Invoke-Apfs {
    & "$app\apfs.exe" @args | Write-Host
    if ($LASTEXITCODE -ne 0) { throw "apfs $args failed" }
}

# The drive in the last line of the log, once it is open with this access.
function Wait-Drive($access) {
    for ($i = 0; $i -lt 120; $i++) {
        $last = @(& "$app\apfs.exe" auto status)[-1]
        if ($last -match "TestVol: opened at (\w:) for $access`$" -and (Test-Path "$($Matches[1])\hello.txt")) { return $Matches[1] }
        Start-Sleep -Milliseconds 250
    }
    & "$app\apfs.exe" auto status | Write-Host
    throw "no drive for $access"
}

if (Test-Path $winfsp) { throw 'WinFsp is already here, so this would not test installing it' }
$path = Get-RawPath

Write-Host '-- install'
Install
if (-not (Test-Path $winfsp)) { throw 'WinFsp is missing' }
Test-RawPath "$path;$app"
Mount-DiskImage $Vhd | Out-Null
$drive = Wait-Drive 'reading'
Invoke-Apfs auto write TestVol
$drive = Wait-Drive 'reading and writing'

Write-Host '-- update while a disk is in use'
[IO.File]::WriteAllText("$drive\before-update.txt", 'kept')
Install
$drive = Wait-Drive 'reading and writing'
if ([IO.File]::ReadAllText("$drive\before-update.txt") -ne 'kept') { throw 'a change was lost' }
Test-RawPath "$path;$app"

Write-Host '-- uninstall while a disk is in use'
$entries = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*'
$entry = Get-ItemProperty $entries | Where-Object DisplayName -Like 'APFS for Windows*'
Write-Host "$($entry.DisplayName), $($entry.UninstallString)"
Start-Process $entry.UninstallString.Trim('"') '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' -Wait
# It goes on in a copy of itself.
for ($i = 0; $i -lt 120 -and ((Test-Path $app) -or (Get-RawPath) -ne $path); $i++) { Start-Sleep -Milliseconds 250 }
if (Test-Path $app) { Get-ChildItem $app | Write-Host; throw 'files are left' }
Test-RawPath $path
if (Get-Service ApfsAuto -ErrorAction SilentlyContinue) { throw 'the service is left' }
if (Test-Path "$drive\") { throw "$drive is still there" }
if (Get-ItemProperty $entries | Where-Object DisplayName -Like 'APFS for Windows*') { throw 'still listed as installed' }
if (-not (Test-Path $winfsp)) { throw 'WinFsp is gone, but other programs may need it' }
Dismount-DiskImage $Vhd | Out-Null
Write-Host 'OK: the installer works'

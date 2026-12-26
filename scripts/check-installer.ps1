# Checks the installer and the taskbar icon on a computer without WinFsp:
# install, use, update, uninstall.
# Usage (as Administrator): check-installer.ps1 -Setup setup.exe -Vhd disk.vhd -Pictures folder
# The VHD must contain the test image made by make-test-image.sh.
param([Parameter(Mandatory)] [string] $Setup, [Parameter(Mandatory)] [string] $Vhd, [string] $Pictures = 'pictures')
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
    # Not -Wait: that would also wait for the icon, which stays.
    $p = Start-Process $Setup '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /LOG=setup.log' -PassThru
    $p.Handle | Out-Null # or else there is no exit code
    if (-not $p.WaitForExit(180000)) { Get-Content setup.log | Write-Host; throw 'setup does not end' }
    if ($p.ExitCode -ne 0) { Get-Content setup.log | Write-Host; throw "setup ended with $($p.ExitCode)" }
    if ((Get-Service ApfsAuto).Status -ne 'Running') { throw 'the service does not run' }
}

Add-Type -AssemblyName System.Drawing, System.Windows.Forms
Add-Type -Namespace Win32 -Name Native -MemberDefinition @'
[DllImport("user32.dll", CharSet = CharSet.Unicode)]
public static extern IntPtr FindWindowW(string name, string title);
[DllImport("user32.dll")]
public static extern bool PostMessageW(IntPtr window, uint message, IntPtr a, IntPtr b);
'@
New-Item $Pictures -ItemType Directory -Force | Out-Null

# The title matters for dialogs: other programs have some of the same class.
function Wait-Window($class, $title = [NullString]::Value) {
    for ($i = 0; $i -lt 60; $i++) {
        $window = [Win32.Native]::FindWindowW($class, $title)
        if ($window -ne [IntPtr]::Zero) { return $window }
        Start-Sleep -Milliseconds 250
    }
    throw "no window of class $class"
}

function Send-Message($window, $message, $a) {
    if (-not [Win32.Native]::PostMessageW($window, $message, $a, 0)) { throw 'the window did not take a message' }
}

# Does what a click on a menu entry does; see the numbers in tray.rs.
function Send-Command($id) { Send-Message (Wait-Window ApfsTray) 0x111 $id }

function Save-Picture($name) {
    Start-Sleep 1
    try {
        $area = [Windows.Forms.Screen]::PrimaryScreen.Bounds
        $image = [Drawing.Bitmap]::new($area.Width, $area.Height)
        [Drawing.Graphics]::FromImage($image).CopyFromScreen($area.Location, [Drawing.Point]::Empty, $area.Size)
        $image.Save("$((Resolve-Path $Pictures).Path)\$name.png")
    } catch { Write-Host "no picture: $_" }
}

function Save-Menu($name) {
    $window = Wait-Window ApfsTray
    [Windows.Forms.Cursor]::Position = [Drawing.Point]::new(500, 600)
    Send-Message $window 0x8002 0
    Wait-Window '#32768' | Out-Null
    Save-Picture $name
    Send-Message $window 0x1F 0 # WM_CANCELMODE closes the menu
    Start-Sleep -Milliseconds 500
}

# The drive in the last line of the log, once it is open with this access.
function Wait-Drive($access) {
    for ($i = 0; $i -lt 120; $i++) {
        $last = @(& "$app\apfs.exe" auto status)[-1]
        if ($last -match "TestVol: opened at (\w:) for $access`$" -and (Test-Path "$($Matches[1])\hello.txt")) { return $Matches[1] }
        Start-Sleep -Milliseconds 250
    }
    Save-Picture 'failed'
    & "$app\apfs.exe" auto status | Write-Host
    Get-Process apfs* | Format-Table Id, ProcessName, StartTime | Out-String | Write-Host
    throw "no drive for $access"
}

if (Test-Path $winfsp) { throw 'WinFsp is already here, so this would not test installing it' }
$path = Get-RawPath

Write-Host '-- install'
Get-ItemProperty HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System |
    Format-List EnableLUA, ConsentPromptBehaviorAdmin, PromptOnSecureDesktop | Out-String | Write-Host
Install
if (-not (Test-Path $winfsp)) { throw 'WinFsp is missing' }
Test-RawPath "$path;$app"
Save-Menu 'menu-no-disk'
Mount-DiskImage $Vhd | Out-Null
$drive = Wait-Drive 'reading'
Save-Picture 'notification'
Save-Menu 'menu-reading'

Write-Host '-- allow changes with the icon'
Send-Command 11 # Uzbek
Save-Menu 'menu-uzbek'
Send-Command 101
$dialog = Wait-Window '#32770' 'APFS for Windows'
Save-Picture 'question'
Send-Message $dialog 0x466 101 # TDM_CLICK_BUTTON, yes
$drive = Wait-Drive 'reading and writing'
Save-Menu 'menu-writing'

Write-Host '-- update while a disk is in use'
[IO.File]::WriteAllText("$drive\before-update.txt", 'kept')
Install
$drive = Wait-Drive 'reading and writing'
if ([IO.File]::ReadAllText("$drive\before-update.txt") -ne 'kept') { throw 'a change was lost' }
Test-RawPath "$path;$app"

Write-Host '-- forbid changes, allow them again and eject with the icon'
Start-Sleep 2
Send-Command 101
$drive = Wait-Drive 'reading'
Start-Sleep 2
Send-Command 101
Send-Message (Wait-Window '#32770' 'APFS for Windows') 0x466 101
$drive = Wait-Drive 'reading and writing'
Start-Sleep 2
Send-Command 102
for ($i = 0; $i -lt 60 -and (Test-Path "$drive\"); $i++) { Start-Sleep -Milliseconds 250 }
Save-Picture 'ejected'
& "$app\apfs.exe" auto status | Write-Host
if (Test-Path "$drive\") { throw 'the disk was not ejected' }
Dismount-DiskImage $Vhd | Out-Null
Mount-DiskImage $Vhd | Out-Null
$drive = Wait-Drive 'reading and writing'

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
if (Get-Process apfs-tray -ErrorAction SilentlyContinue) { throw 'the icon is still there' }
if ((Get-Item 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run').GetValue('APFS for Windows')) { throw 'the icon would still start' }
if (Get-ItemProperty $entries | Where-Object DisplayName -Like 'APFS for Windows*') { throw 'still listed as installed' }
if (-not (Test-Path $winfsp)) { throw 'WinFsp is gone, but other programs may need it' }
Dismount-DiskImage $Vhd | Out-Null
Write-Host 'OK: the installer works'

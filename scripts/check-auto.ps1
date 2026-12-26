# Checks `apfs auto`: plugs a virtual disk in and out and uses its drive.
# Usage (as Administrator): check-auto.ps1 -Apfs apfs.exe -Vhd disk.vhd
# The VHD must contain the test image made by make-test-image.sh.
param([Parameter(Mandatory)] [string] $Apfs, [Parameter(Mandatory)] [string] $Vhd)
$ErrorActionPreference = 'Stop'
$Apfs = (Resolve-Path $Apfs).Path
$Vhd = (Resolve-Path $Vhd).Path
$log = "$env:ProgramFiles\APFS for Windows\log.txt"

function Invoke-Apfs {
    & $Apfs @args | Write-Host
    if ($LASTEXITCODE -ne 0) { throw "apfs $args failed" }
}

# Read while the service has it open.
function Read-Log {
    if (-not (Test-Path $log)) { return @() }
    $stream = [IO.File]::Open($log, 'Open', 'Read', 'ReadWrite, Delete')
    try { return @([IO.StreamReader]::new($stream).ReadToEnd() -split "`r?`n" | Where-Object { $_ }) } finally { $stream.Close() }
}

# Waits for a new line in the log and returns it.
$script:seen = 0
function Wait-Log($pattern) {
    for ($i = 0; $i -lt 120; $i++) {
        $lines = @(Read-Log)
        for ($n = $script:seen; $n -lt $lines.Count; $n++) {
            if ($lines[$n] -match $pattern) { $script:seen = $n + 1; return $lines[$n] }
        }
        Start-Sleep -Milliseconds 250
    }
    throw "'$pattern' did not appear in the log"
}

function Wait-Drive($access) {
    $line = Wait-Log "TestVol: opened at (\w:) for $access`$"
    if ($line -notmatch 'opened at (\w:)') { throw $line }
    $drive = $Matches[1]
    for ($i = 0; $i -lt 40 -and -not (Test-Path "$drive\hello.txt"); $i++) { Start-Sleep -Milliseconds 250 }
    if (-not (Test-Path "$drive\hello.txt")) { throw "$drive has no files" }
    return $drive
}

function Wait-Gone($drive) {
    for ($i = 0; $i -lt 40 -and (Test-Path "$drive\"); $i++) { Start-Sleep -Milliseconds 250 }
    if (Test-Path "$drive\") { throw "$drive is still there" }
}

try {
    Write-Host '-- plugging in opens a read-only drive'
    Invoke-Apfs auto on
    Mount-DiskImage $Vhd | Out-Null
    $drive = Wait-Drive 'reading'
    $refused = $false
    try { [IO.File]::WriteAllText("$drive\no.txt", 'no') } catch { $refused = $true }
    if (-not $refused) { throw 'wrote to a read-only drive' }

    Write-Host '-- a volume can be allowed to change'
    Invoke-Apfs auto write TestVol
    $drive = Wait-Drive 'reading and writing'
    [IO.File]::WriteAllText("$drive\first.txt", 'first')

    Write-Host '-- other apfs programs are kept off the disk'
    $number = (Get-DiskImage $Vhd).Number
    $ErrorActionPreference = 'Continue'
    $text = & $Apfs mkdir --real-disk "\\.\PhysicalDrive$number" /no 2>&1 | Out-String
    $ErrorActionPreference = 'Stop'
    if ($LASTEXITCODE -eq 0 -or $text -notmatch 'another apfs program') { throw "not refused: $text" }

    Write-Host '-- safe removal saves and closes first'
    $id = (Get-CimInstance Win32_DiskDrive | Where-Object Index -EQ $number).PNPDeviceID
    [IO.File]::WriteAllText("$drive\second.txt", 'second')
    pnputil /remove-device $id | Write-Host
    if ($LASTEXITCODE -ne 0) { throw 'Windows could not remove the disk' }
    Wait-Log 'TestVol: closed' | Out-Null
    Wait-Gone $drive
    Dismount-DiskImage $Vhd | Out-Null

    Write-Host '-- plugged in again, it opens as before'
    Mount-DiskImage $Vhd | Out-Null
    $drive = Wait-Drive 'reading and writing'
    if ([IO.File]::ReadAllText("$drive\second.txt") -ne 'second') { throw 'the last change is missing' }
    [IO.File]::WriteAllText("$drive\third.txt", 'third')
    Start-Sleep 6

    Write-Host '-- unplugging without warning'
    Dismount-DiskImage $Vhd | Out-Null
    Wait-Gone $drive

    Write-Host '-- a disk that is there before the service starts'
    Invoke-Apfs auto off
    Mount-DiskImage $Vhd | Out-Null
    $script:seen = @(Read-Log).Count
    Invoke-Apfs auto on
    $drive = Wait-Drive 'reading and writing'
    if ([IO.File]::ReadAllText("$drive\third.txt") -ne 'third') { throw 'a saved change is missing' }

    Write-Host '-- taking the permission back, and stopping'
    Invoke-Apfs auto read-only TestVol
    $drive = Wait-Drive 'reading'
    Invoke-Apfs auto status
    Invoke-Apfs auto off
    Wait-Gone $drive
    if (Get-Service ApfsAuto -ErrorAction SilentlyContinue) { throw 'the service is still installed' }
    Dismount-DiskImage $Vhd | Out-Null
    Write-Host 'OK: opening by itself works'
} finally {
    Write-Host "-- log"
    Read-Log | Write-Host
}

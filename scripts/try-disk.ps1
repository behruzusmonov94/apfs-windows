# Tries writing on a real, EMPTY APFS disk from Windows and reads everything back.
# Run as Administrator:  powershell -ExecutionPolicy Bypass -File try-disk.ps1 -Disk N
# Afterwards run check-disk.sh on a Mac, which checks the disk independently.
param(
    [Parameter(Mandatory)][int]$Disk,
    [string]$Apfs, # default: apfs.exe next to this script
    [int]$BigMB = 2048,
    [switch]$Yes # do not ask; for automated tests
)
$ErrorActionPreference = 'Stop'
# Windows PowerShell does not know $PSScriptRoot yet while it reads the parameters.
if (-not $Apfs) { $Apfs = Join-Path $PSScriptRoot 'apfs.exe' }
$device = "\\.\PhysicalDrive$Disk"

function Invoke-Apfs {
    $out = & $Apfs @args
    if ($LASTEXITCODE -ne 0) { throw "apfs $($args -join ' ') failed" }
    $out
}

$info = Get-Disk -Number $Disk
if ($info.IsBoot -or $info.IsSystem) { throw "Disk $Disk is the one Windows runs from" }
Write-Host "Disk $Disk`: $($info.FriendlyName), $([math]::Round($info.Size / 1e9)) GB"
Invoke-Apfs info $device | Write-Host
$files = @(Invoke-Apfs ls $device / | Where-Object { -not $_.StartsWith('.') })
if ($files.Count -ne 0) { throw "This disk is not empty ($($files -join ', ')). Nothing was changed." }
if (-not $Yes) {
    Write-Host 'Writing is experimental: everything on this disk may be lost.'
    if ((Read-Host "Type $Disk to go on") -ne "$Disk") { throw 'Cancelled. Nothing was changed.' }
}

$work = Join-Path ([IO.Path]::GetTempPath()) "apfs-try-$PID"
$source = "$work\apfs-test"
New-Item -ItemType Directory "$source\many", "$source\nested\a\b", "$source\delete-me" | Out-Null
try {
    # Test files: many small ones, one large one, and names beyond ASCII.
    $random = New-Object Random 1
    foreach ($i in 1..2000) {
        $bytes = New-Object byte[] $random.Next(20000)
        $random.NextBytes($bytes)
        [IO.File]::WriteAllBytes("$source\many\f$i.bin", $bytes)
    }
    $block = New-Object byte[] 1MB
    $big = [IO.File]::Create("$source\big.bin")
    foreach ($i in 1..$BigMB) {
        if ($i % 64 -eq 1) { $random.NextBytes($block) }
        [BitConverter]::GetBytes($i).CopyTo($block, 0)
        $big.Write($block, 0, $block.Length)
    }
    $big.Close()
    $name = 'O' + [char]0x2018 + 'zbek stra' + [char]0xDF + 'e ' + [char]0x416 + '.txt'
    [IO.File]::WriteAllText("$source\nested\a\b\$name", 'salom')
    [IO.File]::WriteAllText("$source\nested\empty.txt", '')
    Copy-Item "$source\many\f1*.bin" "$source\delete-me"

    $lines = Get-ChildItem $source -Recurse -File | Where-Object FullName -NotLike '*\delete-me\*' | ForEach-Object {
        $path = $_.FullName.Substring($source.Length + 1).Replace('\', '/')
        # Moved after copying, see below.
        if ($path -eq 'big.bin') { $path = 'nested/moved.bin' }
        (Get-FileHash $_.FullName).Hash.ToLower() + '  ' + $path
    }
    [IO.File]::WriteAllText("$source\manifest.txt", ($lines -join "`n") + "`n")

    $time = [Diagnostics.Stopwatch]::StartNew()
    Invoke-Apfs put --real-disk $device $source /apfs-test | Write-Host
    $size = (Get-ChildItem $source -Recurse -File | Measure-Object Length -Sum).Sum / 1MB
    Write-Host ('Writing: {0:N0} MB/s' -f ($size / $time.Elapsed.TotalSeconds))
    Invoke-Apfs mv --real-disk $device /apfs-test/big.bin /apfs-test/nested/moved.bin
    Invoke-Apfs rm --real-disk $device /apfs-test/delete-me -r
    Invoke-Apfs mkdir --real-disk $device /apfs-test/finished

    $time.Restart()
    Invoke-Apfs cp $device /apfs-test "$work\back" | Write-Host
    Write-Host ('Reading: {0:N0} MB/s' -f ($size / $time.Elapsed.TotalSeconds))
    if (Test-Path "$work\back\delete-me") { throw 'A deleted directory is still there' }
    foreach ($line in $lines) {
        $hash, $path = $line -split '  ', 2
        if ((Get-FileHash "$work\back\$path").Hash -ne $hash) { throw "Contents differ: $path" }
    }
    Write-Host "OK: $($lines.Count) files written and read back. Now eject the disk and run check-disk.sh on a Mac."
} finally {
    Remove-Item $work -Recurse -Force
}

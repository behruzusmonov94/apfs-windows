# APFS for Windows

A fast, open-source APFS driver in Rust. The goal: format an external SSD as
APFS on a Mac and use it on Windows like any other drive.

**Status: early.** Reading works from the command line. Opening a disk as a
Windows drive, for reading or also for writing, works and has passed a first test
on a USB SSD. Writing is experimental in every form. Use it only on
disks that hold nothing you need.

## Installing on Windows

Download `apfs-windows-setup.exe` from the
[releases](https://github.com/behruzusmonov94/apfs-windows/releases) and run it (64-bit Windows 10 or 11 on Intel or AMD). It installs
WinFsp if needed, and from then on APFS disks open as drives when they are plugged
in. It is not signed, so Windows
may warn about an unknown publisher.

An icon next to the clock, perhaps behind the `^` arrow, shows the connected disks:
grey without one, blue for reading, with an orange dot for writing. Its menu

- opens a disk in Explorer,
- allows changes on it, or takes that back (**experimental, only for disks that hold
  nothing you need**; Windows asks for an administrator's permission),
- ejects it safely before you unplug it,
- switches between English, Uzbek and Russian.

Hiding the icon does not stop anything. It comes back from the Start menu.

Uninstall it in the Windows settings. WinFsp stays, since other programs may use
it, and can be uninstalled there too.

## Opening an SSD as a Windows drive by hand

1. Install [WinFsp](https://github.com/winfsp/winfsp/releases).
2. Open a terminal as Administrator and find the disk:

   ```
   apfs disks
   ```
3. Open it, with the disk name printed above. The drive stays until Ctrl+C.

   ```
   apfs mount \\.\PhysicalDrive1 E:
   ```

This drive is read-only. To also create, change and delete files with Explorer and
other programs (**experimental, only for disks that hold nothing you need**):

```
apfs mount \\.\PhysicalDrive1 E: --write --real-disk
```

Changes reach the disk within a few seconds. Unplugging it early or losing power
should cost only the last of them, not the volume.

Press Ctrl+C before unplugging the disk. If Windows offers to format the disk,
decline: that would erase it.

macOS file permissions are ignored, so everyone using the PC can read the whole
drive, and change it if it is writable. Windows attributes such as "hidden" are
not stored. Characters that Windows forbids in names, such as `:` and `?`, are
replaced by characters from the Unicode private-use area.

## Opening disks automatically, from a terminal

The installer turns this on and its icon does the same as these commands. Without it, install WinFsp and run once as
Administrator:

```
apfs auto on
```

This installs a Windows service. From then on APFS disks appear in Explorer when
they are plugged in, also after a restart, without a terminal. They open for
reading only until you allow more for a volume (**experimental, only for disks
that hold nothing you need**):

```
apfs auto write NAME           # NAME as `apfs disks` shows it
apfs auto read-only NAME       # take that back
apfs auto status               # what it does and did last
apfs auto off                  # remove the service
```

Before unplugging, use "Safely Remove Hardware" in the taskbar. If the disk was
changed on another computer while this one slept, the drive is opened anew
instead of mixing old and new data. Volumes that share a container with others
open for reading only.

## Commands

```
apfs info DISK                 # containers and volumes
apfs ls   DISK [PATH] [-l]
apfs cat  DISK PATH
apfs cp   DISK PATH DEST       # copy a file or a whole tree
apfs disks                     # Windows: find APFS disks
apfs mount DISK [DRIVE]        # Windows: open as a drive; --write allows changes
```

These change an image (keep a copy of it) or, with `--real-disk`, a real disk on
Windows:

```
apfs put   DISK FROM PATH      # copy a local file or tree onto the volume
apfs mkdir DISK PATH
apfs mv    DISK PATH NEW_PATH
apfs rm    DISK PATH [-r]
```

`DISK` is an image or a raw device: `\\.\PhysicalDrive1` on Windows (run as
Administrator; `Get-Disk` in PowerShell shows the number) or `/dev/rdiskN` on
macOS (with `sudo`). If a disk has several volumes, choose one with
`--volume NAME`.

## What works

| Feature | State |
|---|---|
| Case-sensitive and case-insensitive volumes | yes |
| Sparse files, clones, hard links, symlinks | yes |
| Compressed files (zlib, LZVN, LZFSE) | yes |
| Encrypted (FileVault) volumes | planned |
| Read-only drive on Windows (WinFsp) | yes; tried on one USB SSD so far |
| Writing to images from the command line | experimental |
| Writing to disks from the command line (Windows) | experimental; passed a first test on a USB SSD |
| Writable Windows drive (WinFsp) | experimental; passed a first test on a USB SSD |
| Opening disks automatically on Windows | experimental; tried on one USB SSD, for reading |
| Snapshots, sealed system volumes, Fusion Drives | no |

Internal disks of Macs with a T2 or Apple silicon chip cannot be read on another
computer: their keys never leave the chip.

## Trying it on an empty disk

1. On a Mac, erase the disk in Disk Utility: format APFS, scheme GUID Partition
   Map. **This deletes everything on it.**
2. On Windows, put `apfs.exe` and `scripts/try-disk.ps1` in one folder and run as
   Administrator, with the number that `Get-Disk` shows:

   ```
   powershell -ExecutionPolicy Bypass -File try-disk.ps1 -Disk N
   ```

   It refuses disks that have files on them, writes about 2 GB, reads everything
   back and prints the speed.
3. Back on the Mac, run `scripts/check-disk.sh /Volumes/NAME`. It compares every
   file and lets Apple's checker verify the volume.

## How writing works

As on macOS, changes never overwrite data in use. Everything new goes to free
blocks, and a single superblock write at the end makes it take effect, so an
interrupted write should leave either the old state or the new one. Long copies
are committed in several such steps, and a writable drive commits every few
seconds. If the disk fails, the drive goes back to the last commit and becomes
read-only.

Refused, with nothing changed: volumes that are encrypted, sealed or have
snapshots (Time Machine makes those), containers too large for the simple space
manager layout (tested up to 4 TB), changing compressed files in place, deleting
or renaming files with several hard links, and, on case-insensitive volumes,
names with letters newer than the Unicode tables used here.

## Layout

- `crates/vfs-core`: devices, partitions, cache and the `FileSystem` trait;
  independent of APFS so that other filesystems (NTFS is planned) can share it
- `crates/apfs-core`: the APFS driver
- `crates/vfs-mount`: shows any `FileSystem` as a Windows drive through WinFsp
- `crates/apfs-cli`: the `apfs` command and the Windows service
- `crates/apfs-tray`: the icon next to the clock
- `crates/apfs-status`: what the service tells the icon
- `installer`: the Windows installer (Inno Setup)

## Development

```
cargo test --workspace
cargo build --release
```

On macOS the tests build real APFS images and compare every file with what macOS
reads. They also feed the driver thousands of damaged images to check that it
never panics. Writing is tested by random changes, simulated power cuts and by
taking turns with macOS on the same volume, with Apple's `fsck_apfs` checking the
result each time. CI then mounts the same images on Windows, both as files and as an
attached disk, compares every file again, writes to an
image and to an attached virtual disk on Windows, from the command line and
through a writable drive, and checks the results on macOS. It also plugs a
virtual disk in and out while the automatic service runs. Sleeping is only
tested without Windows, by changing an image behind the driver's back. The
installer is tried on a computer without WinFsp, with the icon's commands: install,
allow changes, eject, update, uninstall.

A disk is also filled up and unplugged again and again while programs write to it.
On macOS, 40,000 files go onto a 2 TB disk, and the power is cut at random moments.
Apple's `fsck_apfs` checks the disks after all of this.

The driver is written from Apple's published *Apple File System Reference*.
Please do not copy code from GPL projects such as `apfs-fuse` or `linux-apfs-rw`.

## License

MIT or Apache-2.0, at your option.

Mounting uses WinFsp - Windows File System Proxy, Copyright (C) Bill
Zissimopoulos, <https://github.com/winfsp/winfsp>, under its exception for
open-source software. The installer contains its unmodified release.

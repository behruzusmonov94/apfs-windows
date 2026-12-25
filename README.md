# APFS for Windows

A fast, open-source APFS driver in Rust. The goal: format an external SSD as
APFS on a Mac and use it on Windows like any other drive.

**Status: early.** Reading works from the command line. Opening a disk as a
Windows drive is implemented but has not been tried on real hardware yet.
Writing is experimental: it works from the command line on images and, on
Windows, on real disks. Use it only on disks that hold nothing you need.

## Opening an SSD as a Windows drive

1. Install [WinFsp](https://github.com/winfsp/winfsp/releases).
2. Open a terminal as Administrator and find the disk:

   ```
   apfs disks
   ```
3. Open it, with the disk name printed above. The drive stays until Ctrl+C.

   ```
   apfs mount \\.\PhysicalDrive1 E:
   ```

Press Ctrl+C before unplugging the disk. If Windows offers to format the disk,
decline: that would erase it.

macOS file permissions are ignored, so everyone using the PC can read the whole
drive. Characters that Windows forbids in names, such as `:` and `?`, are
replaced by characters from the Unicode private-use area.

## Commands

```
apfs info DISK                 # containers and volumes
apfs ls   DISK [PATH] [-l]
apfs cat  DISK PATH
apfs cp   DISK PATH DEST       # copy a file or a whole tree
apfs disks                     # Windows: find APFS disks
apfs mount DISK [DRIVE]        # Windows: open as a read-only drive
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
| Read-only drive on Windows (WinFsp) | implemented, not yet tried on real hardware |
| Writing to images from the command line | experimental |
| Writing to disks from the command line (Windows) | experimental; passed a first test on a USB SSD |
| Writable Windows drive | planned |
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
are committed in several such steps.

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
- `crates/apfs-cli`: the `apfs` command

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
image and to an attached virtual disk on Windows and checks both on macOS.

The driver is written from Apple's published *Apple File System Reference*.
Please do not copy code from GPL projects such as `apfs-fuse` or `linux-apfs-rw`.

## License

MIT or Apache-2.0, at your option.

Mounting uses WinFsp - Windows File System Proxy, Copyright (C) Bill
Zissimopoulos, <https://github.com/winfsp/winfsp>, under its exception for
open-source software. WinFsp is installed separately.

# APFS for Windows

A fast, open-source APFS driver in Rust. The goal: format an external SSD as
APFS on a Mac and use it on Windows like any other drive.

**Status: early.** Reading works from the command line. Opening a disk as a
Windows drive is implemented but has not been tried on real hardware yet.
Writing is experimental and works only on disk images: real disks are only ever
opened read-only.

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

These change an image and refuse real disks. Keep a copy of the image:

```
apfs put   IMAGE FROM PATH     # copy a local file or tree into the image
apfs mkdir IMAGE PATH
apfs mv    IMAGE PATH NEW_PATH
apfs rm    IMAGE PATH [-r]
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
| Writing to image files from the command line | experimental |
| Writing to real disks, writable Windows drive | planned |
| Snapshots, sealed system volumes, Fusion Drives | no |

Internal disks of Macs with a T2 or Apple silicon chip cannot be read on another
computer: their keys never leave the chip.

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
attached disk, compares every file again, writes to an image on Windows and
checks that image on macOS.

The driver is written from Apple's published *Apple File System Reference*.
Please do not copy code from GPL projects such as `apfs-fuse` or `linux-apfs-rw`.

## License

MIT or Apache-2.0, at your option.

Mounting uses WinFsp - Windows File System Proxy, Copyright (C) Bill
Zissimopoulos, <https://github.com/winfsp/winfsp>, under its exception for
open-source software. WinFsp is installed separately.

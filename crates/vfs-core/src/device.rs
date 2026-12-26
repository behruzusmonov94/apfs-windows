use std::{fs::File, io, path::Path, sync::Arc};

use crate::Result;

/// Random-access, thread-safe source of bytes.
pub trait BlockDevice: Send + Sync {
    fn size(&self) -> u64;
    /// Fills all of `buf` or fails.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()>;
    /// Writes all of `buf` or fails. Devices are read-only unless they override this.
    fn write_at(&self, _buf: &[u8], _offset: u64) -> Result<()> {
        Err(io::Error::from(io::ErrorKind::ReadOnlyFilesystem).into())
    }
    /// Returns once everything written so far is on stable storage.
    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

/// A disk image, or a raw device such as `\\.\PhysicalDrive1` or `/dev/rdisk4`.
pub struct FileDevice {
    file: File,
    size: u64,
    /// Raw devices only accept requests that are multiples of the sector size.
    align: u64,
    /// Held for as long as a real disk is open through `open_disk`.
    _lock: Option<Lock>,
}

#[cfg(windows)]
type Lock = std::os::windows::io::OwnedHandle;
#[cfg(not(windows))]
type Lock = std::convert::Infallible;

/// Disks cannot be opened exclusively, so a mutex with a name that all users
/// and services share stands in for the lock. Windows drops it with its last
/// handle, however the program ends.
#[cfg(windows)]
fn lock_disk(number: u32) -> Result<Lock> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS},
        System::Threading::CreateMutexW,
    };
    let name: Vec<u16> = format!("Global\\apfs-disk-{number}\0").encode_utf16().collect();
    // SAFETY: the name is NUL-terminated; a returned handle is ours to close.
    let (lock, error) = unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        let error = io::Error::last_os_error();
        ((!handle.is_null()).then(|| OwnedHandle::from_raw_handle(handle)), error)
    };
    let code = error.raw_os_error().unwrap_or(0) as u32;
    match lock {
        Some(lock) if code != ERROR_ALREADY_EXISTS => Ok(lock),
        // Denied means that it exists, but belongs to the background service.
        None if code != ERROR_ACCESS_DENIED => Err(error.into()),
        _ => Err(crate::Error::unsupported("another apfs program is using this disk (see `apfs auto status`)")),
    }
}

/// Covers both 512-byte and 4K-sector drives.
const RAW_ALIGN: u64 = 4096;

impl FileDevice {
    /// Opens read-only.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path)?;
        if is_raw_device(path, &file)? {
            let size = raw_device_size(&file)?;
            Ok(Self { file, size, align: RAW_ALIGN, _lock: None })
        } else {
            let size = file.metadata()?.len();
            Ok(Self { file, size, align: 1, _lock: None })
        }
    }

    /// Opens a real disk such as `\\.\PhysicalDrive1`, and keeps every other
    /// program of this project that uses this function off it.
    ///
    /// Windows itself refuses writes to parts of the disk that it has mounted.
    /// Other systems are not supported: macOS keeps its own state for every APFS
    /// disk that is plugged in, and writing behind its back could destroy data.
    #[cfg(windows)]
    pub fn open_disk(path: impl AsRef<Path>, write: bool) -> Result<Self> {
        let path = path.as_ref();
        let name = path.to_string_lossy().to_ascii_lowercase();
        let number = name.strip_prefix(r"\\.\physicaldrive").and_then(|n| n.parse::<u32>().ok());
        let Some(number) = number else {
            return Err(crate::Error::unsupported(r"writing to anything but \\.\PhysicalDriveN"));
        };
        let lock = lock_disk(number)?;
        let file = File::options().read(true).write(write).open(path)?;
        let size = raw_device_size(&file)?;
        Ok(Self { file, size, align: RAW_ALIGN, _lock: Some(lock) })
    }

    /// Opens a disk image for writing and locks it against other writers.
    /// Real disks are refused.
    pub fn open_image_for_writing(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if is_raw_device(path, &File::open(path)?)? {
            return Err(crate::Error::unsupported("writing to a real disk without --real-disk"));
        }
        let file = File::options().read(true).write(true).open(path)?;
        file.try_lock().map_err(|_| crate::Error::unsupported("the image is in use by another program"))?;
        let size = file.metadata()?.len();
        Ok(Self { file, size, align: 1, _lock: None })
    }

    fn check_range(&self, len: usize, offset: u64) -> Result<()> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.size => Ok(()),
            _ => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "read past end of device").into()),
        }
    }
}

impl BlockDevice for FileDevice {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        self.check_range(buf.len(), offset)?;
        let a = self.align;
        if offset.is_multiple_of(a) && (buf.len() as u64).is_multiple_of(a) {
            return Ok(read_exact_at(&self.file, buf, offset)?);
        }
        let start = offset - offset % a;
        // The device size is a multiple of the sector size but maybe not of `a`.
        let end = (offset + buf.len() as u64).next_multiple_of(a).min(self.size);
        let mut bounce = vec![0; (end - start) as usize];
        read_exact_at(&self.file, &mut bounce, start)?;
        let skip = (offset - start) as usize;
        buf.copy_from_slice(&bounce[skip..skip + buf.len()]);
        Ok(())
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        self.check_range(buf.len(), offset)?;
        // The filesystem writes whole blocks, but a partition may start anywhere.
        if self.align != 1 && !(offset.is_multiple_of(512) && buf.len().is_multiple_of(512)) {
            return Err(crate::Error::unsupported("unaligned write to a disk"));
        }
        Ok(write_all_at(&self.file, buf, offset)?)
    }

    fn flush(&self) -> Result<()> {
        Ok(self.file.sync_all()?)
    }
}

/// A byte range of another device, e.g. one partition.
pub struct Slice {
    inner: Arc<dyn BlockDevice>,
    start: u64,
    len: u64,
}

impl Slice {
    pub fn new(inner: Arc<dyn BlockDevice>, start: u64, len: u64) -> Result<Self> {
        match start.checked_add(len) {
            Some(end) if end <= inner.size() => Ok(Self { inner, start, len }),
            _ => Err(crate::Error::corrupt("partition extends past the end of the disk")),
        }
    }
}

impl BlockDevice for Slice {
    fn size(&self) -> u64 {
        self.len
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        match offset.checked_add(buf.len() as u64) {
            Some(end) if end <= self.len => self.inner.read_at(buf, self.start + offset),
            _ => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "read past end of partition").into()),
        }
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        match offset.checked_add(buf.len() as u64) {
            Some(end) if end <= self.len => self.inner.write_at(buf, self.start + offset),
            _ => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "write past end of partition").into()),
        }
    }

    fn flush(&self) -> Result<()> {
        self.inner.flush()
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_raw_device(_: &Path, file: &File) -> io::Result<bool> {
    use std::os::unix::fs::FileTypeExt;
    let t = file.metadata()?.file_type();
    Ok(t.is_block_device() || t.is_char_device())
}

#[cfg(windows)]
fn is_raw_device(path: &Path, _: &File) -> io::Result<bool> {
    // Windows accepts either slash here.
    let path = path.to_string_lossy().replace('/', "\\");
    Ok(path.starts_with(r"\\.\") || path.to_ascii_lowercase().starts_with(r"\\?\physicaldrive"))
}

#[cfg(target_os = "macos")]
fn raw_device_size(file: &File) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;
    const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419;
    let (mut size, mut count) = (0u32, 0u64);
    // SAFETY: each ioctl writes exactly one u32 / u64 through the given pointer.
    let ok = unsafe {
        libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKSIZE, &mut size) == 0
            && libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKCOUNT, &mut count) == 0
    };
    if ok {
        Ok(size as u64 * count)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn raw_device_size(mut file: &File) -> io::Result<u64> {
    io::Seek::seek(&mut file, io::SeekFrom::End(0))
}

#[cfg(windows)]
fn raw_device_size(file: &File) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{
        Ioctl::{GET_LENGTH_INFORMATION, IOCTL_DISK_GET_LENGTH_INFO},
        IO::DeviceIoControl,
    };
    let mut info = GET_LENGTH_INFORMATION { Length: 0 };
    let mut returned = 0u32;
    // SAFETY: the output buffer is a GET_LENGTH_INFORMATION of the size passed.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_DISK_GET_LENGTH_INFO,
            std::ptr::null(),
            0,
            (&mut info as *mut GET_LENGTH_INFORMATION).cast(),
            size_of::<GET_LENGTH_INFORMATION>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Ok(info.Length as u64)
    } else {
        Err(io::Error::last_os_error())
    }
}

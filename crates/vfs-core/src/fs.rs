use crate::Result;

/// Filesystem-specific file number (inode number, MFT record, ...).
pub type FileId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Clone)]
pub struct Metadata {
    pub id: FileId,
    pub kind: FileKind,
    /// Size of the contents as a reader sees them (after decompression).
    pub size: u64,
    /// Unix permission bits.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Hard links for files, number of entries for directories.
    pub links: u32,
    /// Nanoseconds since the Unix epoch.
    pub created: i64,
    pub modified: i64,
    pub accessed: i64,
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub id: FileId,
    pub kind: FileKind,
}

/// An open file. Reads take `&self`, so one handle can serve many threads.
pub trait FileHandle: Send + Sync {
    fn size(&self) -> u64;
    /// Fills `buf` from `offset`; returns less than `buf.len()` only at end of file.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize>;
}

pub trait FileSystem: Send + Sync {
    fn root(&self) -> FileId;
    fn metadata(&self, id: FileId) -> Result<Metadata>;
    fn lookup(&self, dir: FileId, name: &str) -> Result<DirEntry>;
    fn read_dir(&self, dir: FileId) -> Result<Vec<DirEntry>>;
    fn open(&self, id: FileId) -> Result<Box<dyn FileHandle>>;
    fn read_link(&self, id: FileId) -> Result<String>;

    /// Resolves a `/`-separated path from the root without following symlinks.
    fn resolve(&self, path: &str) -> Result<FileId> {
        path.split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .try_fold(self.root(), |dir, name| Ok(self.lookup(dir, name)?.id))
    }
}

/// New timestamps in nanoseconds since the Unix epoch; `None` keeps the old one.
#[derive(Debug, Clone, Copy, Default)]
pub struct Times {
    pub created: Option<i64>,
    pub modified: Option<i64>,
    pub accessed: Option<i64>,
}

/// A filesystem that can be changed while it is in use.
///
/// Changes are visible at once but may be lost in a crash or power cut until
/// [`WritableFileSystem::sync`] returns. Writing contents does not change a
/// file's timestamps.
pub trait WritableFileSystem: FileSystem {
    /// Total and free bytes.
    fn space(&self) -> Result<(u64, u64)>;
    /// Whether this much more data fits.
    fn has_room(&self, bytes: u64) -> Result<bool>;
    fn create(&self, dir: FileId, name: &str, is_dir: bool) -> Result<FileId>;
    /// Writes all of `data`, growing the file if needed.
    fn write(&self, id: FileId, offset: u64, data: &[u8]) -> Result<()>;
    /// Cuts a file off or extends it with zeros.
    fn set_size(&self, id: FileId, size: u64) -> Result<()>;
    fn set_times(&self, id: FileId, times: Times) -> Result<()>;
    /// Whether [`WritableFileSystem::remove`] would accept the entry.
    fn check_remove(&self, dir: FileId, name: &str) -> Result<()>;
    /// Deletes a file, a symbolic link or an empty directory.
    fn remove(&self, dir: FileId, name: &str) -> Result<()>;
    /// Renames or moves an entry; `replace` allows deleting a file in the way.
    fn rename(&self, dir: FileId, name: &str, new_dir: FileId, new_name: &str, replace: bool) -> Result<()>;
    /// Makes everything written so far permanent.
    fn sync(&self) -> Result<()>;
}

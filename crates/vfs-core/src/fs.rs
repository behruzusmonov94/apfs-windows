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

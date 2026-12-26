//! A filesystem as Windows programs expect to see it: backslash paths, UTF-16
//! names, Windows attributes, times and symbolic links.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use vfs_core::{winname, DirEntry, Error, FileId, FileKind, FileSystem, Metadata, Result, Times, WritableFileSystem};

use crate::promises::Promises;

pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_DIRECTORY: u32 = 0x10;
pub const ATTR_NORMAL: u32 = 0x80;
pub const ATTR_REPARSE_POINT: u32 = 0x400;
pub const TAG_SYMLINK: u32 = 0xA000_000C;

/// Longest name a Windows directory entry can carry, in UTF-16 units.
pub const MAX_NAME: usize = 255;
const MAX_LINKS: u32 = 32;
pub(crate) const ALLOCATION_UNIT: u64 = 4096;
/// Beyond what is promised, for changing files in place and for small files.
const SPARE: u64 = 4 << 20;

/// Same layout as WinFsp's `FSP_FSCTL_FILE_INFO`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FileInfo {
    pub attributes: u32,
    pub reparse_tag: u32,
    pub allocation_size: u64,
    pub file_size: u64,
    pub creation_time: u64,
    pub last_access_time: u64,
    pub last_write_time: u64,
    pub change_time: u64,
    pub index_number: u64,
    pub hard_links: u32,
    pub ea_size: u32,
}

pub struct Options {
    /// Filesystem name shown in the drive's properties, e.g. "APFS".
    pub fs_name: String,
    pub label: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub case_sensitive: bool,
}

/// A file or directory found by path.
#[derive(Debug, Clone)]
pub struct Node {
    pub id: FileId,
    pub info: FileInfo,
    /// Path with the spelling stored on disk.
    pub path: String,
    /// Directories from the root down to the one containing this node.
    ancestors: Vec<FileId>,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.info.attributes & (ATTR_DIRECTORY | ATTR_REPARSE_POINT) == ATTR_DIRECTORY
    }

    pub fn is_link(&self) -> bool {
        self.info.attributes & ATTR_REPARSE_POINT != 0
    }
}

pub struct Entry {
    pub name: Vec<u16>,
    pub info: FileInfo,
}

pub struct View {
    pub fs: Arc<dyn FileSystem>,
    /// The same filesystem, if it may be changed.
    writer: Option<Arc<dyn WritableFileSystem>>,
    promises: Mutex<Promises>,
    pub options: Options,
}

impl View {
    pub fn new(fs: Arc<dyn FileSystem>, options: Options) -> Self {
        Self { fs, writer: None, promises: Mutex::default(), options }
    }

    pub fn writable(fs: Arc<dyn WritableFileSystem>, options: Options) -> Self {
        Self { fs: fs.clone(), writer: Some(fs), promises: Mutex::default(), options }
    }

    pub fn writer(&self) -> Option<&dyn WritableFileSystem> {
        self.writer.as_deref()
    }

    /// Total and free bytes.
    pub fn space(&self) -> Result<(u64, u64)> {
        let Some(writer) = self.writer() else { return Ok((self.options.total_bytes, self.options.free_bytes)) };
        let (total, free) = writer.space()?;
        Ok((total, free.saturating_sub(self.promises().total())))
    }

    fn promises(&self) -> MutexGuard<'_, Promises> {
        self.promises.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Call this for every handle that is opened, and [`View::closed`] afterwards.
    pub fn opened(&self, id: FileId) {
        self.promises().opened(id);
    }

    pub fn closed(&self, id: FileId) {
        self.promises().closed(id);
    }

    /// Whether a file could grow to `size`.
    pub fn check_size(&self, id: FileId, size: u64) -> Result<()> {
        self.check_growth(&self.promises(), self.fs.metadata(id)?.size, size)
    }

    fn check_growth(&self, promises: &Promises, old: u64, new: u64) -> Result<()> {
        let needed = Promises::needed(old, new);
        let all = needed.saturating_add(promises.total()).saturating_add(SPARE);
        if needed == 0 || self.change()?.has_room(all)? {
            Ok(())
        } else {
            Err(Error::NoSpace)
        }
    }

    /// Changes the size of an open file and sets space aside if it grows.
    pub fn set_size(&self, id: FileId, size: u64) -> Result<()> {
        let mut promises = self.promises();
        let old = self.fs.metadata(id)?.size;
        self.check_growth(&promises, old, size)?;
        self.change()?.set_size(id, size)?;
        promises.resized(id, old, size);
        Ok(())
    }

    /// Writes to an open file. `promised` data comes from the cache of Windows.
    pub fn write(&self, id: FileId, offset: u64, data: &[u8], promised: bool) -> Result<()> {
        let mut promises = self.promises();
        let writer = self.change()?;
        let len = data.len() as u64;
        if !promised && promises.total() > 0 {
            // Must not take the space that other data was promised.
            let needed = promises.uncovered(id, offset, len);
            if needed > 0 && !writer.has_room(needed.saturating_add(promises.total()))? {
                return Err(Error::NoSpace);
            }
        }
        writer.write(id, offset, data)?;
        promises.written(id, offset, len);
        Ok(())
    }

    /// Current properties of a file found earlier.
    pub fn refresh(&self, node: &Node) -> Result<FileInfo> {
        Ok(self.info(name_of(&node.path), &self.fs.metadata(node.id)?, &node.ancestors))
    }

    fn change(&self) -> Result<&dyn WritableFileSystem> {
        self.writer().ok_or_else(|| Error::unsupported("changing a read-only drive"))
    }

    /// Splits a path into its existing directory and the last name.
    fn parent(&self, path: &[u16]) -> Result<(Node, String)> {
        let at = path.iter().rposition(|&c| c == b'\\' as u16).ok_or(Error::NotFound)?;
        let dir = match self.find(&path[..at]) {
            Err(Error::NotFound) => return Err(Error::NotADirectory),
            other => other?,
        };
        if !dir.is_dir() {
            return Err(Error::NotADirectory);
        }
        let name = String::from_utf16(&path[at + 1..]).map_err(|_| Error::unsupported("invalid Unicode in a name"))?;
        Ok((dir, name))
    }

    pub fn create(&self, path: &[u16], is_dir: bool) -> Result<Node> {
        let (dir, name) = self.parent(path)?;
        if self.entry(&dir, &name).is_ok() {
            return Err(Error::AlreadyExists);
        }
        self.change()?.create(dir.id, &winname::decode(&name), is_dir)?;
        self.child(&dir, &name)
    }

    /// Whether [`View::remove`] would work.
    pub fn check_remove(&self, path: &[u16]) -> Result<()> {
        let (dir, name) = self.parent(path)?;
        self.change()?.check_remove(dir.id, &self.entry(&dir, &name)?.name)
    }

    pub fn remove(&self, path: &[u16]) -> Result<()> {
        let (dir, name) = self.parent(path)?;
        self.change()?.remove(dir.id, &self.entry(&dir, &name)?.name)
    }

    /// Renames or moves; returns where the file is now.
    pub fn rename(&self, from: &[u16], to: &[u16], replace: bool) -> Result<Node> {
        let ((dir, name), (new_dir, new_name)) = (self.parent(from)?, self.parent(to)?);
        let old = self.entry(&dir, &name)?.name;
        self.change()?.rename(dir.id, &old, new_dir.id, &winname::decode(&new_name), replace)?;
        self.child(&new_dir, &new_name)
    }

    /// Sets the Windows times that are not zero.
    pub fn set_times(&self, id: FileId, created: u64, accessed: u64, modified: u64) -> Result<()> {
        let time = |t: u64| (t != 0).then(|| unix_time(t));
        let times = Times { created: time(created), accessed: time(accessed), modified: time(modified) };
        self.change()?.set_times(id, times)
    }

    /// Finds `\dir\file`. A missing last component is `NotFound`; a problem
    /// earlier in the path is `NotADirectory`.
    pub fn find(&self, path: &[u16]) -> Result<Node> {
        let path = String::from_utf16(path).map_err(|_| Error::NotFound)?;
        let root = self.fs.root();
        let mut node = Node {
            id: root,
            info: self.info("", &self.fs.metadata(root)?, &[]),
            path: "\\".into(),
            ancestors: Vec::new(),
        };
        let mut parts = path.split('\\').filter(|p| !p.is_empty()).peekable();
        while let Some(part) = parts.next() {
            if !node.is_dir() {
                return Err(Error::NotADirectory);
            }
            node = match self.child(&node, part) {
                Err(Error::NotFound) if parts.peek().is_some() => return Err(Error::NotADirectory),
                other => other?,
            };
        }
        Ok(node)
    }

    fn entry(&self, dir: &Node, name: &str) -> Result<DirEntry> {
        let decoded = winname::decode(name);
        match self.fs.lookup(dir.id, &decoded) {
            // The name on disk may really contain a private-use character.
            Err(Error::NotFound) if decoded != name => self.fs.lookup(dir.id, name),
            other => other,
        }
    }

    /// Finds one entry of a directory by its Windows name.
    pub fn child(&self, dir: &Node, name: &str) -> Result<Node> {
        let entry = self.entry(dir, name)?;
        let mut ancestors = dir.ancestors.clone();
        ancestors.push(dir.id);
        let info = self.info(&entry.name, &self.fs.metadata(entry.id)?, &ancestors);
        let separator = if dir.path.ends_with('\\') { "" } else { "\\" };
        let path = format!("{}{separator}{}", dir.path, winname::encode(&entry.name));
        Ok(Node { id: entry.id, info, path, ancestors })
    }

    /// Directory contents sorted by name, so that a listing can resume after any name.
    pub fn list(&self, dir: &Node) -> Result<Vec<Entry>> {
        let mut inside = dir.ancestors.clone();
        inside.push(dir.id);
        let mut entries = Vec::new();
        for e in self.fs.read_dir(dir.id)? {
            let name: Vec<u16> = winname::encode(&e.name).encode_utf16().collect();
            if name.len() > MAX_NAME {
                continue;
            }
            // One damaged file must not hide the rest of the directory.
            let info = match self.fs.metadata(e.id) {
                Ok(meta) => self.info(&e.name, &meta, &inside),
                Err(_) if e.kind == FileKind::Directory => {
                    FileInfo { attributes: ATTR_DIRECTORY, ..Default::default() }
                }
                Err(_) => FileInfo { attributes: ATTR_NORMAL, ..Default::default() },
            };
            entries.push(Entry { name, info });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    /// Entries that come after `marker` in the order of [`View::list`].
    pub fn after<'e>(entries: &'e [Entry], marker: Option<&[u16]>) -> &'e [Entry] {
        let start = marker.map_or(0, |m| entries.partition_point(|e| *e.name <= *m));
        &entries[start..]
    }

    /// `REPARSE_DATA_BUFFER` describing a symbolic link.
    pub fn reparse_data(&self, link: &Node) -> Result<Vec<u8>> {
        let target: Vec<u16> = self.windows_target(&self.fs.read_link(link.id)?).encode_utf16().collect();
        const RELATIVE: u32 = 1;
        let bytes = u16::try_from(target.len() * 2)
            .ok()
            .filter(|&n| n <= 8 << 10)
            .ok_or_else(|| Error::corrupt("symbolic link target too long"))?;
        let mut out = Vec::with_capacity(20 + 2 * bytes as usize);
        out.extend(TAG_SYMLINK.to_le_bytes());
        out.extend((12 + 2 * bytes).to_le_bytes()); // length after this 8-byte header
        out.extend(0u16.to_le_bytes());
        for offset in [0, bytes] {
            // substitute name, then print name
            out.extend(offset.to_le_bytes());
            out.extend(bytes.to_le_bytes());
        }
        out.extend(RELATIVE.to_le_bytes());
        for _ in 0..2 {
            out.extend(target.iter().flat_map(|c| c.to_le_bytes()));
        }
        Ok(out)
    }

    /// Removes this volume's macOS mount point from an absolute link target.
    fn strip_mount_point<'t>(&self, target: &'t str) -> &'t str {
        target
            .strip_prefix("/Volumes/")
            .and_then(|t| t.strip_prefix(&*self.options.label))
            .filter(|t| t.is_empty() || t.starts_with('/'))
            .map_or(target, |t| if t.is_empty() { "/" } else { t })
    }

    /// Absolute targets become relative to this drive's root: other macOS
    /// disks do not exist here, so links to them stay broken.
    fn windows_target(&self, target: &str) -> String {
        self.strip_mount_point(target)
            .split('/')
            .map(|p| if p == "." || p == ".." { p.to_owned() } else { winname::encode(p) })
            .collect::<Vec<_>>()
            .join("\\")
    }

    fn info(&self, name: &str, meta: &Metadata, containing: &[FileId]) -> FileInfo {
        let mut attributes = 0;
        let mut size = 0;
        match meta.kind {
            FileKind::Directory => attributes |= ATTR_DIRECTORY,
            FileKind::Symlink => {
                attributes |= ATTR_REPARSE_POINT;
                // Windows wants to know up front whether a link leads to a directory.
                let target = self.fs.read_link(meta.id).ok();
                let kind = target.and_then(|t| self.follow(containing.to_vec(), &t, &mut 0));
                if matches!(kind, Some((_, FileKind::Directory))) {
                    attributes |= ATTR_DIRECTORY;
                }
            }
            FileKind::File | FileKind::Other => size = meta.size,
        }
        if name.starts_with('.') {
            attributes |= ATTR_HIDDEN; // as Finder does
        }
        if attributes == 0 {
            attributes = ATTR_NORMAL;
        }
        FileInfo {
            attributes,
            reparse_tag: if meta.kind == FileKind::Symlink { TAG_SYMLINK } else { 0 },
            allocation_size: size.checked_next_multiple_of(ALLOCATION_UNIT).unwrap_or(size),
            file_size: size,
            creation_time: file_time(meta.created),
            last_access_time: file_time(meta.accessed),
            last_write_time: file_time(meta.modified),
            change_time: file_time(meta.modified),
            index_number: meta.id,
            ..Default::default()
        }
    }

    /// Follows a link target from inside the directory at the end of `stack`.
    fn follow(&self, mut stack: Vec<FileId>, target: &str, links: &mut u32) -> Option<(Vec<FileId>, FileKind)> {
        *links += 1;
        if *links > MAX_LINKS {
            return None;
        }
        if target.starts_with('/') {
            stack = vec![self.fs.root()];
        }
        let mut parts = self.strip_mount_point(target).split('/').filter(|p| !matches!(*p, "" | ".")).peekable();
        while let Some(part) = parts.next() {
            if part == ".." {
                if stack.len() > 1 {
                    stack.pop();
                }
                continue;
            }
            let entry = self.fs.lookup(*stack.last()?, part).ok()?;
            let kind = match entry.kind {
                FileKind::Directory => {
                    stack.push(entry.id);
                    FileKind::Directory
                }
                FileKind::Symlink => {
                    let kind;
                    (stack, kind) = self.follow(stack, &self.fs.read_link(entry.id).ok()?, links)?;
                    kind
                }
                other => other,
            };
            if kind != FileKind::Directory {
                return parts.peek().is_none().then_some((stack, kind));
            }
        }
        Some((stack, FileKind::Directory))
    }
}

fn name_of(path: &str) -> &str {
    path.rsplit('\\').next().unwrap_or("")
}

const EPOCH_1970: u64 = 116_444_736_000_000_000;

/// The reverse of [`file_time`].
fn unix_time(t: u64) -> i64 {
    (t as i64).saturating_sub(EPOCH_1970 as i64).saturating_mul(100)
}

pub fn file_time_now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    file_time(now.as_nanos() as i64)
}

/// Unix nanoseconds to 100 ns units since 1601.
fn file_time(ns: i64) -> u64 {
    (ns.div_euclid(100) + EPOCH_1970 as i64).max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(file_time(0), 116_444_736_000_000_000);
        assert_eq!(file_time(1_000_000_000), 116_444_736_010_000_000);
        assert_eq!(unix_time(file_time(1_234_567_890_123_456_700)), 1_234_567_890_123_456_700);
        assert_eq!(file_time(i64::MIN), 116_444_736_000_000_000 - 92_233_720_368_547_759);
    }
}

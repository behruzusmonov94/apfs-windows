//! A filesystem as Windows programs expect to see it: backslash paths, UTF-16
//! names, Windows attributes, times and symbolic links.

use std::sync::Arc;

use vfs_core::{winname, Error, FileId, FileKind, FileSystem, Metadata, Result};

pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_DIRECTORY: u32 = 0x10;
pub const ATTR_NORMAL: u32 = 0x80;
pub const ATTR_REPARSE_POINT: u32 = 0x400;
pub const TAG_SYMLINK: u32 = 0xA000_000C;

/// Longest name a Windows directory entry can carry, in UTF-16 units.
pub const MAX_NAME: usize = 255;
const MAX_LINKS: u32 = 32;
const ALLOCATION_UNIT: u64 = 4096;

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
    pub options: Options,
}

impl View {
    pub fn new(fs: Arc<dyn FileSystem>, options: Options) -> Self {
        Self { fs, options }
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

    /// Finds one entry of a directory by its Windows name.
    pub fn child(&self, dir: &Node, name: &str) -> Result<Node> {
        let decoded = winname::decode(name);
        let entry = match self.fs.lookup(dir.id, &decoded) {
            // The name on disk may really contain a private-use character.
            Err(Error::NotFound) if decoded != name => self.fs.lookup(dir.id, name)?,
            other => other?,
        };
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

/// Unix nanoseconds to 100 ns units since 1601.
fn file_time(ns: i64) -> u64 {
    (ns.div_euclid(100) + 116_444_736_000_000_000).max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(file_time(0), 116_444_736_000_000_000);
        assert_eq!(file_time(1_000_000_000), 116_444_736_010_000_000);
        assert_eq!(file_time(i64::MIN), 116_444_736_000_000_000 - 92_233_720_368_547_759);
    }
}

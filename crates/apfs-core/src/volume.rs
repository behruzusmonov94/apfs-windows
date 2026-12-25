use std::{cmp::Ordering, ops::ControlFlow, sync::Arc};

use vfs_core::{DirEntry, Error, FileHandle, FileId, FileKind, FileSystem, Metadata, Result};

use crate::{
    btree::{Resolver, Tree, Visit},
    bytes::{slice, text, u16_at, u32_at, u64_at},
    compress,
    container::{Container, VolumeInfo, INCOMPAT_CASE_INSENSITIVE, INCOMPAT_NORMALIZATION_INSENSITIVE},
    file::{Extent, Stream},
    live::Shared,
    name::NameRules,
};

const ROOT_DIR: u64 = 2;

const TYPE_INODE: u8 = 3;
const TYPE_XATTR: u8 = 4;
const TYPE_FILE_EXTENT: u8 = 8;
const TYPE_DIR_REC: u8 = 9;

const UF_COMPRESSED: u32 = 0x20;
const XATTR_DECMPFS: &str = "com.apple.decmpfs";
const XATTR_RESOURCE_FORK: &str = "com.apple.ResourceFork";
const XATTR_SYMLINK: &str = "com.apple.fs.symlink";
const MAX_SMALL_XATTR: u64 = 1 << 20;

pub struct Volume {
    container: Arc<Container>,
    info: VolumeInfo,
    source: Source,
    rules: NameRules,
    hashed_names: bool,
}

/// Where a volume's records come from.
pub(crate) enum Source {
    /// The last checkpoint on disk.
    Disk(Resolver),
    /// A volume that is being changed.
    Live(Arc<Shared>),
}

struct Inode {
    /// Id under which the file's extents are stored; clones differ from the inode id.
    private_id: u64,
    created: i64,
    modified: i64,
    accessed: i64,
    links: u32,
    bsd_flags: u32,
    uid: u32,
    gid: u32,
    mode: u16,
    size: u64,
}

enum Xattr {
    Embedded(Vec<u8>),
    Stream { id: u64, size: u64 },
}

/// Splits a record key's first word into object id and record type.
fn key_head(key: &[u8]) -> Option<(u64, u8)> {
    let v = u64_at(key, 0).ok()?;
    Some((v & 0x0FFF_FFFF_FFFF_FFFF, (v >> 60) as u8))
}

impl Volume {
    pub(crate) fn new(container: Arc<Container>, info: VolumeInfo, source: Source) -> Self {
        let fold_case = info.incompat & INCOMPAT_CASE_INSENSITIVE != 0;
        let hashed_names = info.incompat & (INCOMPAT_CASE_INSENSITIVE | INCOMPAT_NORMALIZATION_INSENSITIVE) != 0;
        Self { container, info, source, rules: NameRules { fold_case }, hashed_names }
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    /// Total and free bytes. All volumes of a container share its space.
    pub fn space(&self) -> Result<(u64, u64)> {
        let total = self.container.size();
        let used = self.container.volumes()?.iter().fold(0u64, |sum, v| sum.saturating_add(v.used_bytes));
        Ok((total, total.saturating_sub(used)))
    }

    /// Visits the records of one type belonging to `id`. `skip` returns
    /// `Ordering::Less` for keys that come before the wanted range.
    fn records(&self, id: u64, kind: u8, skip: &dyn Fn(&[u8]) -> Ordering, visit: &mut Visit<'_>) -> Result<()> {
        let wanted = (id, kind);
        let cmp = |k: &[u8]| match key_head(k) {
            Some(head) => head.cmp(&wanted).then_with(|| skip(k)),
            None => Ordering::Less,
        };
        let visit: &mut Visit<'_> = &mut |k, v| {
            if key_head(k) == Some(wanted) {
                visit(k, v)
            } else {
                Ok(ControlFlow::Break(()))
            }
        };
        match &self.source {
            Source::Disk(resolver) => Tree::new(&self.container, self.info.root_tree_oid, *resolver).scan(&cmp, visit),
            Source::Live(shared) => shared.scan(&cmp, visit),
        }
    }

    fn inode(&self, id: u64) -> Result<Inode> {
        let mut found = None;
        self.records(id, TYPE_INODE, &|_| Ordering::Equal, &mut |_, v| {
            found = Some(parse_inode(v)?);
            Ok(ControlFlow::Break(()))
        })?;
        found.ok_or(Error::NotFound)
    }

    fn xattr(&self, id: u64, name: &str) -> Result<Option<Xattr>> {
        const DATA_STREAM: u16 = 1;
        let mut found = None;
        self.records(id, TYPE_XATTR, &|_| Ordering::Equal, &mut |k, v| {
            let len = u16_at(k, 8)? as usize;
            if text(slice(k, 10, len)?)? != name {
                return Ok(ControlFlow::Continue(()));
            }
            let data = slice(v, 4, u16_at(v, 2)? as usize)?;
            found = Some(if u16_at(v, 0)? & DATA_STREAM != 0 {
                Xattr::Stream { id: u64_at(data, 0)?, size: u64_at(data, 8)? }
            } else {
                Xattr::Embedded(data.to_vec())
            });
            Ok(ControlFlow::Break(()))
        })?;
        Ok(found)
    }

    fn small_xattr(&self, id: u64, name: &str) -> Result<Option<Vec<u8>>> {
        self.xattr(id, name)?
            .map(|x| match x {
                Xattr::Embedded(data) => Ok(data),
                Xattr::Stream { id, size } => self.stream(id, size)?.read_all(MAX_SMALL_XATTR),
            })
            .transpose()
    }

    fn stream(&self, id: u64, size: u64) -> Result<Stream> {
        let block_size = self.container.block_size() as u64;
        let mut stream = Stream::new(self.container.clone(), size);
        self.records(id, TYPE_FILE_EXTENT, &|_| Ordering::Equal, &mut |k, v| {
            let block = u64_at(v, 8)?;
            let physical = match block {
                0 => None,
                b => Some(b.checked_mul(block_size).ok_or_else(|| Error::corrupt("file extent out of range"))?),
            };
            let len = u64_at(v, 0)? & 0x00FF_FFFF_FFFF_FFFF;
            stream.push(Extent { logical: u64_at(k, 8)?, len, physical })?;
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(stream)
    }

    fn entry_name(&self, key: &[u8]) -> Result<String> {
        let (len, start) =
            if self.hashed_names { ((u32_at(key, 8)? & 0x3FF) as usize, 12) } else { (u16_at(key, 8)? as usize, 10) };
        text(slice(key, start, len)?)
    }

    fn entry(&self, key: &[u8], val: &[u8]) -> Result<DirEntry> {
        let kind = match u16_at(val, 16)? & 0xF {
            4 => FileKind::Directory,
            8 => FileKind::File,
            10 => FileKind::Symlink,
            _ => FileKind::Other,
        };
        Ok(DirEntry { name: self.entry_name(key)?, id: u64_at(val, 0)?, kind })
    }

    fn require_dir(&self, id: u64) -> Result<()> {
        match kind_of(self.inode(id)?.mode) {
            FileKind::Directory => Ok(()),
            _ => Err(Error::NotADirectory),
        }
    }
}

impl FileSystem for Volume {
    fn root(&self) -> FileId {
        ROOT_DIR
    }

    fn metadata(&self, id: FileId) -> Result<Metadata> {
        let inode = self.inode(id)?;
        let kind = kind_of(inode.mode);
        let mut size = inode.size;
        if kind == FileKind::File && inode.bsd_flags & UF_COMPRESSED != 0 {
            if let Some(attr) = self.small_xattr(id, XATTR_DECMPFS)? {
                size = compress::logical_size(&attr)?;
            }
        }
        Ok(Metadata {
            id,
            kind,
            size,
            mode: inode.mode as u32 & 0o7777,
            uid: inode.uid,
            gid: inode.gid,
            links: inode.links,
            created: inode.created,
            modified: inode.modified,
            accessed: inode.accessed,
        })
    }

    fn lookup(&self, dir: FileId, name: &str) -> Result<DirEntry> {
        self.require_dir(dir)?;
        let hash = self.rules.hash(name);
        let key_hash = |k: &[u8]| u32_at(k, 8).unwrap_or(0) >> 10;
        let mut found = None;
        if self.hashed_names {
            self.records(dir, TYPE_DIR_REC, &|k| key_hash(k).cmp(&hash), &mut |k, v| {
                if key_hash(k) != hash {
                    return Ok(ControlFlow::Break(()));
                }
                if self.rules.equal(&self.entry_name(k)?, name) {
                    found = Some(self.entry(k, v)?);
                    return Ok(ControlFlow::Break(()));
                }
                Ok(ControlFlow::Continue(()))
            })?;
        }
        // Our Unicode tables may differ from Apple's, so a hash miss on a
        // non-ASCII name is not conclusive.
        if found.is_none() && !(self.hashed_names && name.is_ascii()) {
            self.records(dir, TYPE_DIR_REC, &|_| Ordering::Equal, &mut |k, v| {
                let candidate = self.entry_name(k)?;
                let same = if self.hashed_names { self.rules.equal(&candidate, name) } else { candidate == name };
                if same {
                    found = Some(self.entry(k, v)?);
                    return Ok(ControlFlow::Break(()));
                }
                Ok(ControlFlow::Continue(()))
            })?;
        }
        found.ok_or(Error::NotFound)
    }

    fn read_dir(&self, dir: FileId) -> Result<Vec<DirEntry>> {
        self.require_dir(dir)?;
        let mut entries = Vec::new();
        self.records(dir, TYPE_DIR_REC, &|_| Ordering::Equal, &mut |k, v| {
            entries.push(self.entry(k, v)?);
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(entries)
    }

    fn open(&self, id: FileId) -> Result<Box<dyn FileHandle>> {
        let inode = self.inode(id)?;
        if kind_of(inode.mode) != FileKind::File {
            return Err(Error::NotAFile);
        }
        if inode.bsd_flags & UF_COMPRESSED != 0 {
            if let Some(attr) = self.small_xattr(id, XATTR_DECMPFS)? {
                return compress::Header::parse(&attr)?.open(&attr, || match self.xattr(id, XATTR_RESOURCE_FORK)? {
                    Some(Xattr::Stream { id, size }) => Ok(Box::new(self.stream(id, size)?)),
                    Some(Xattr::Embedded(data)) => Ok(Box::new(compress::Inline(data))),
                    None => Err(Error::corrupt("compressed file has no data")),
                });
            }
        }
        if let Source::Live(shared) = &self.source {
            return Ok(Box::new(shared.open(id)));
        }
        Ok(Box::new(self.stream(inode.private_id, inode.size)?))
    }

    fn read_link(&self, id: FileId) -> Result<String> {
        text(&self.small_xattr(id, XATTR_SYMLINK)?.ok_or(Error::NotFound)?)
    }
}

fn kind_of(mode: u16) -> FileKind {
    match mode & 0o170000 {
        0o040000 => FileKind::Directory,
        0o100000 => FileKind::File,
        0o120000 => FileKind::Symlink,
        _ => FileKind::Other,
    }
}

fn parse_inode(v: &[u8]) -> Result<Inode> {
    Ok(Inode {
        private_id: u64_at(v, 8)?,
        created: u64_at(v, 16)? as i64,
        modified: u64_at(v, 24)? as i64,
        accessed: u64_at(v, 40)? as i64,
        links: u32_at(v, 56)?,
        bsd_flags: u32_at(v, 68)?,
        uid: u32_at(v, 72)?,
        gid: u32_at(v, 76)?,
        mode: u16_at(v, 80)?,
        size: data_stream_size(v)?,
    })
}

/// The size lives in an optional extended field; inodes without one are empty.
fn data_stream_size(inode: &[u8]) -> Result<u64> {
    const FIELDS: usize = 92;
    const DSTREAM: u8 = 8;
    if inode.len() <= FIELDS {
        return Ok(0);
    }
    let count = u16_at(inode, FIELDS)? as usize;
    let mut data = FIELDS + 4 + count * 4;
    for i in 0..count {
        let field = slice(inode, FIELDS + 4 + i * 4, 4)?;
        if field[0] == DSTREAM {
            return u64_at(inode, data);
        }
        data += (u16_at(field, 2)? as usize).next_multiple_of(8);
    }
    Ok(0)
}

impl Volume {
    /// Directory entries whose stored hash differs from ours. For tests only.
    #[doc(hidden)]
    pub fn hash_mismatches(&self, dir: FileId) -> Result<Vec<String>> {
        let mut bad = Vec::new();
        self.records(dir, TYPE_DIR_REC, &|_| Ordering::Equal, &mut |k, _| {
            let name = self.entry_name(k)?;
            if u32_at(k, 8)? >> 10 != self.rules.hash(&name) {
                bad.push(name);
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(bad)
    }
}

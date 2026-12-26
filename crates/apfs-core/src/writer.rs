//! Changing files and directories.

use std::{
    cmp::Ordering,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use vfs_core::{Error, FileId, FileKind, Result, Times};

use crate::{
    btree::Visit,
    bytes::{put_u16, put_u32, put_u64, slice, text, u16_at, u32_at, u64_at},
    container::{Container, INCOMPAT_CASE_INSENSITIVE, INCOMPAT_NORMALIZATION_INSENSITIVE},
    name::NameRules,
    txn::Env,
    write_tree::{compare_omap, forget_location, omap_key, omap_value, EditTree, Kind, Record},
};

const EXTENT: u8 = 2;
const INODE: u8 = 3;
const XATTR: u8 = 4;
const SIBLING_LINK: u8 = 5;
const DSTREAM: u8 = 6;
const FILE_EXTENT: u8 = 8;
const DIR_ENTRY: u8 = 9;
const SIBLING_MAP: u8 = 12;

const SUBTYPE_OMAP: u32 = 0xB;
const SUBTYPE_FS: u32 = 0xE;
const SUBTYPE_EXTENTS: u32 = 0xF;

const FEATURES_KNOWN: u64 = 0x1F;
const LEN_MASK: u64 = 0x00FF_FFFF_FFFF_FFFF;
const EXTENT_LEN_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;
const EXTENT_KIND_NEW: u64 = 1 << 60;

// Inode fields.
const PARENT: usize = 0;
const PRIVATE_ID: usize = 8;
const CREATED: usize = 16;
const MODIFIED: usize = 24;
const CHANGED: usize = 32;
const ACCESSED: usize = 40;
const FLAGS: usize = 48;
const LINKS: usize = 56;
const GENERATION: usize = 64;
const BSD_FLAGS: usize = 68;
const OWNER: usize = 72;
const MODE: usize = 80;
const FIELDS: usize = 92;
const FLAG_DIR_STATS: u64 = 0x2 | 0x4;
const FLAG_SPARSE: u64 = 0x200;
const FLAG_NO_RESOURCE_FORK: u64 = 0x8000;
const UF_COMPRESSED: u32 = 0x20;
const FIELD_NAME: u8 = 4;
const FIELD_DSTREAM: u8 = 8;
const FIELD_SPARSE: u8 = 13;
const FIELD_NAME_FLAGS: u8 = 0x2;
const FIELD_SYSTEM: u8 = 0x20;
const FIELD_SPARSE_FLAGS: u8 = 0x28;

const ROOT_DIR: u64 = 2;
/// Ids below this are reserved by the filesystem.
const FIRST_USER_ID: u64 = 16;
const MAX_NAME: usize = 255;
/// Data is written in pieces of this size.
const PIECE: u64 = 8 << 20;

/// Makes changes to one volume. Nothing takes effect until [`Writer::commit`];
/// dropping the writer abandons the changes.
///
/// Container and volume features that this code does not maintain (snapshots,
/// encryption, sealing, Fusion Drives) are refused when the writer is opened.
pub struct Writer {
    env: Env,
    volume_oid: u64,
    superblock: Vec<u8>,
    rules: NameRules,
    files: EditTree,
    extents: EditTree,
    omap: EditTree,
    broken: bool,
    /// Leave modification times alone when contents change; the caller sets them.
    pub(crate) keep_times: bool,
    index: usize,
}

fn key(id: u64, kind: u8) -> Vec<u8> {
    (id | (kind as u64) << 60).to_le_bytes().to_vec()
}

fn key_with(id: u64, kind: u8, rest: u64) -> Vec<u8> {
    [key(id, kind), rest.to_le_bytes().to_vec()].concat()
}

fn head(k: &[u8]) -> (u64, u8) {
    let v = u64_at(k, 0).unwrap_or(0);
    (v & EXTENT_LEN_MASK, (v >> 60) as u8)
}

fn compare_extents(a: &[u8], b: &[u8]) -> Ordering {
    head(a).cmp(&head(b))
}

/// Orders file-system records by object, type, then the type's own key.
fn compare_files(a: &[u8], b: &[u8]) -> Ordering {
    let rest = |k: &[u8], from: usize| -> Vec<u8> { k.get(from..).unwrap_or(&[]).to_vec() };
    head(a).cmp(&head(b)).then_with(|| match head(a).1 {
        DIR_ENTRY => {
            let field = |k: &[u8]| u32_at(k, 8).unwrap_or(0);
            field(a).cmp(&field(b)).then_with(|| rest(a, 12).cmp(&rest(b, 12)))
        }
        XATTR => rest(a, 10).cmp(&rest(b, 10)),
        SIBLING_LINK | FILE_EXTENT => u64_at(a, 8).unwrap_or(0).cmp(&u64_at(b, 8).unwrap_or(0)),
        _ => Ordering::Equal,
    })
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

/// Size information of a file, from its inode's extended field.
#[derive(Clone, Copy)]
struct Stream {
    id: u64,
    size: u64,
}

struct Found {
    key: Vec<u8>,
    id: u64,
    kind: FileKind,
}

impl Writer {
    pub fn open(container: Arc<Container>, volume: usize) -> Result<Self> {
        let info = container.volume_info(volume)?;
        let volume_oid = container.volume_oids[volume];
        let sb = container.object(container.omap_lookup(container.omap_root, volume_oid, container.xid)?)?.to_vec();
        let known = INCOMPAT_CASE_INSENSITIVE | INCOMPAT_NORMALIZATION_INSENSITIVE;
        let supported = !info.encrypted
            && !info.sealed
            && info.incompat & !known == 0
            && info.incompat & known != 0
            && u64_at(&sb, 40)? & !FEATURES_KNOWN == 0
            && u64_at(&sb, 48)? == 0;
        if !supported {
            return Err(Error::unsupported("writing to a volume with these features (such as encryption)"));
        }
        if u64_at(&sb, 216)? != 0 {
            return Err(Error::unsupported("writing to a volume that has snapshots"));
        }
        if u64_at(&sb, 160)? != 0 || u64_at(&sb, 168)? != 0 {
            return Err(Error::unsupported("writing to a volume with a pending revert"));
        }
        let env = Env::begin(container)?;
        let omap_root = env.container.omap_tree(info.omap_oid)?;
        let kind = Kind::Virtual { omap_root };
        Ok(Self {
            files: EditTree::open(&env, kind, info.root_tree_oid, SUBTYPE_FS, compare_files, true)?,
            extents: EditTree::open(&env, Kind::Physical, u64_at(&sb, 144)?, SUBTYPE_EXTENTS, compare_extents, true)?,
            omap: EditTree::open(&env, Kind::Physical, omap_root, SUBTYPE_OMAP, compare_omap, true)?,
            rules: NameRules { fold_case: info.incompat & INCOMPAT_CASE_INSENSITIVE != 0 },
            volume_oid,
            broken: false,
            keep_times: false,
            index: volume,
            superblock: sb,
            env,
        })
    }

    pub fn root(&self) -> FileId {
        ROOT_DIR
    }

    /// Whether so much is pending that the changes should be committed now.
    /// Going far beyond this point makes [`Writer::commit`] fail.
    pub fn should_commit(&self) -> bool {
        self.env.should_commit() || !self.has_room(0, true)
    }

    /// Whether [`Writer::write`] would accept this much data.
    pub(crate) fn has_room_for(&self, bytes: u64) -> bool {
        self.has_room(bytes / self.env.block_size as u64 + 2, false)
    }

    fn has_room(&self, blocks: u64, frees_space: bool) -> bool {
        self.env.has_room(blocks + 2 * self.files.changed_nodes() as u64, frees_space)
    }

    /// Runs one operation. If it fails after changing something, the pending
    /// changes no longer make sense together and must never be committed.
    fn operation<T>(&mut self, run: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.broken {
            return Err(Error::unsupported("continuing after a failed change"));
        }
        let before = self.env.changes;
        let result = run(self);
        self.broken = result.is_err() && self.env.changes != before;
        result
    }

    /// Fails before anything is changed if the disk is too full for an operation
    /// that needs `blocks` for data, with a reserve for the trees and the commit.
    fn require_space(&self, blocks: u64, frees_space: bool) -> Result<()> {
        if self.has_room(blocks, frees_space) {
            Ok(())
        } else {
            Err(Error::NoSpace)
        }
    }

    /// Whether an operation failed half-way, so that nothing can be committed.
    pub(crate) fn is_broken(&self) -> bool {
        self.broken
    }

    /// The transaction that this writer's changes come after.
    pub(crate) fn last_transaction(&self) -> u64 {
        self.env.container.xid
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.files.is_dirty() || self.extents.is_dirty()
    }

    /// Visits the file-system records from the first that `position` does not call `Less`.
    pub(crate) fn scan(&mut self, position: &dyn Fn(&[u8]) -> Ordering, visit: &mut Visit<'_>) -> Result<()> {
        self.files.scan(&self.env, position, visit)
    }

    /// Total and free bytes, counting pending changes.
    pub(crate) fn space(&self) -> Result<(u64, u64)> {
        let (c, bs) = (&self.env.container, self.env.block_size as i64);
        let used = c.volumes()?.iter().fold(0u64, |sum, v| sum.saturating_add(v.used_bytes));
        let used = used.saturating_add_signed(self.env.volume_blocks.saturating_mul(bs));
        Ok((c.size(), c.size().saturating_sub(used)))
    }

    pub(crate) fn size(&mut self, id: FileId) -> Result<u64> {
        let inode = self.inode(id)?;
        field(&inode, FIELD_DSTREAM)?.map_or(Ok(0), |f| u64_at(&f, 0))
    }

    /// Where `len` bytes of a file are: (length, position on the device or none for a hole).
    pub(crate) fn locate(&mut self, id: FileId, offset: u64, len: u64) -> Result<Vec<(u64, Option<u64>)>> {
        let stream = u64_at(&self.inode(id)?, PRIVATE_ID)?;
        let end = offset + len.min(self.size(id)?.saturating_sub(offset));
        let start = match self.files.floor(&self.env, &key_with(stream, FILE_EXTENT, offset))? {
            Some((k, _)) if head(&k) == (stream, FILE_EXTENT) => k,
            _ => key_with(stream, FILE_EXTENT, offset),
        };
        let extents = self.files.collect(&self.env, &start, &mut |k, _| {
            head(k) == (stream, FILE_EXTENT) && u64_at(k, 8).is_ok_and(|at| at < end)
        })?;
        let (mut at, mut out) = (offset, Vec::new());
        for (k, v) in extents {
            let (first, len, block) = self.file_extent(&k, &v)?;
            let to = (first + len).min(end);
            if first > at {
                out.push((first - at, None));
                at = first;
            }
            if to > at {
                let on_disk = (block != 0).then(|| block * self.env.block_size as u64 + (at - first));
                out.push((to - at, on_disk));
                at = to;
            }
        }
        if at < end {
            out.push((end - at, None));
        }
        Ok(out)
    }

    /// Finds an entry; the id is that of the file, not of a symlink's target.
    pub fn lookup(&mut self, dir: FileId, name: &str) -> Result<FileId> {
        Ok(self.find(dir, name)?.ok_or(Error::NotFound)?.id)
    }

    pub fn create_file(&mut self, dir: FileId, name: &str) -> Result<FileId> {
        self.require_space(0, false)?;
        self.operation(|w| w.create(dir, name, 0o100644))
    }

    pub fn create_dir(&mut self, dir: FileId, name: &str) -> Result<FileId> {
        self.require_space(0, false)?;
        self.operation(|w| w.create(dir, name, 0o040755))
    }

    fn create(&mut self, dir: FileId, name: &str, mode: u16) -> Result<FileId> {
        self.check_name(name)?;
        let parent = self.directory(dir)?;
        if self.find(dir, name)?.is_some() {
            return Err(Error::AlreadyExists);
        }
        let id = self.new_file_id()?;
        let time = now();
        let is_dir = mode & 0o170000 == 0o040000;
        let mut inode = vec![0; FIELDS];
        put_u64(&mut inode, PARENT, dir);
        put_u64(&mut inode, PRIVATE_ID, id);
        for field in [CREATED, MODIFIED, CHANGED, ACCESSED] {
            put_u64(&mut inode, field, time);
        }
        put_u64(&mut inode, FLAGS, FLAG_NO_RESOURCE_FORK);
        put_u32(&mut inode, LINKS, !is_dir as u32);
        put_u32(&mut inode, GENERATION, 1);
        inode[OWNER..OWNER + 8].copy_from_slice(&parent[OWNER..OWNER + 8]);
        put_u16(&mut inode, MODE, mode);
        let inode = with_field(&inode, FIELD_NAME, FIELD_NAME_FLAGS, Some(&c_string(name)))?;
        self.files.put(&mut self.env, &key(id, INODE), &inode)?;
        self.link(dir, name, id, if is_dir { 4 } else { 8 }, time)?;
        self.count(if is_dir { FileKind::Directory } else { FileKind::File }, 1)?;
        Ok(id)
    }

    /// Writes `data` at `offset`, growing the file if needed.
    pub fn write(&mut self, id: FileId, offset: u64, data: &[u8]) -> Result<()> {
        self.require_space(data.len() as u64 / self.env.block_size as u64 + 2, false)?;
        self.operation(|w| w.write_now(id, offset, data))
    }

    fn write_now(&mut self, id: FileId, offset: u64, data: &[u8]) -> Result<()> {
        offset.checked_add(data.len() as u64).filter(|&e| e < 1 << 60).ok_or(Error::NoSpace)?;
        if self.stream_for_writing(id)?.size < offset {
            self.extend(id, offset)?;
        }
        for (i, piece) in data.chunks(PIECE as usize).enumerate() {
            self.write_piece(id, offset + i as u64 * PIECE, piece)?;
        }
        Ok(())
    }

    /// Cuts a file off, or extends it with zeros.
    pub fn truncate(&mut self, id: FileId, size: u64) -> Result<()> {
        let frees_space = size <= self.size(id)?;
        // The last block is written anew.
        self.require_space(1, frees_space)?;
        self.operation(|w| w.truncate_now(id, size))
    }

    fn truncate_now(&mut self, id: FileId, size: u64) -> Result<()> {
        let stream = self.stream_for_writing(id)?;
        if size >= stream.size {
            return if size < 1 << 60 { self.extend(id, size) } else { Err(Error::NoSpace) };
        }
        let bs = self.env.block_size as u64;
        let keep = size.next_multiple_of(bs);
        let holes = self.punch(stream.id, keep, u64::MAX)?;
        self.update_stream(id, size, 0, -(holes as i64))?;
        let tail = size % bs;
        if tail != 0 {
            // Clear what is left behind the new end in the last block.
            let start = size - tail;
            let data = self.read_block(stream.id, start)?[..tail as usize].to_vec();
            self.write_piece(id, start, &data)?;
        }
        Ok(())
    }

    /// Grows a file. The new part is a hole, which reads as zeros and takes no space.
    fn extend(&mut self, id: FileId, size: u64) -> Result<()> {
        let bs = self.env.block_size as u64;
        let stream = self.stream_for_writing(id)?;
        let from = stream.size.next_multiple_of(bs);
        if stream.size < from.min(size) {
            // What follows the old end in its last block may be anything.
            self.write_piece(id, stream.size, &vec![0; (from.min(size) - stream.size) as usize])?;
        }
        let to = size.next_multiple_of(bs);
        if from < to {
            let before = self.punch(stream.id, from, to)?;
            let mut hole = vec![0; 24];
            put_u64(&mut hole, 0, to - from);
            self.files.put(&mut self.env, &key_with(stream.id, FILE_EXTENT, from), &hole)?;
            self.ensure_stream(stream.id)?;
            self.update_stream(id, size, 0, (to - from) as i64 - before as i64)?;
        }
        Ok(())
    }

    /// Cuts a large file down towards `size`, a bounded amount at a time.
    /// Returns whether to call again, after committing if `should_commit` says so;
    /// the rest is then small enough for [`Writer::truncate`] or [`Writer::remove`].
    pub fn shrink(&mut self, id: FileId, size: u64) -> Result<bool> {
        self.require_space(0, true)?;
        self.operation(|w| w.shrink_now(id, size))
    }

    fn shrink_now(&mut self, id: FileId, size: u64) -> Result<bool> {
        const SMALL: u64 = 4 << 20;
        const STEP: u64 = 1 << 30;
        let inode = self.inode(id)?;
        let stream = u64_at(&inode, PRIVATE_ID)?;
        let refs = self.files.get(&self.env, &key(stream, DSTREAM))?.map_or(Ok(1), |v| u32_at(&v, 0))?;
        let plain = u16_at(&inode, MODE)? & 0o170000 == 0o100000 && u32_at(&inode, BSD_FLAGS)? & UF_COMPRESSED == 0;
        // Shared contents are not freed, so there is nothing to do bit by bit.
        if !plain || refs != 1 || u32_at(&inode, LINKS)? != 1 {
            return Ok(false);
        }
        let mut end = field(&inode, FIELD_DSTREAM)?.map_or(Ok(0), |f| u64_at(&f, 0))?;
        let target = size.checked_next_multiple_of(self.env.block_size as u64).ok_or(Error::NoSpace)?;
        let mut done = 0;
        while end > target.saturating_add(SMALL) {
            if done >= STEP || self.should_commit() && done > 0 {
                return Ok(true);
            }
            let last = self.files.floor(&self.env, &key_with(stream, FILE_EXTENT, u64::MAX))?;
            let Some((k, v)) = last.filter(|(k, _)| head(k) == (stream, FILE_EXTENT)) else { return Ok(false) };
            let (at, len, _) = self.file_extent(&k, &v)?;
            let from = at.max(target).max((at + len).saturating_sub(STEP));
            if from >= at + len {
                return Ok(false);
            }
            let holes = self.punch(stream, from, u64::MAX)?;
            end = end.min(from);
            self.update_stream(id, end, 0, -(holes as i64))?;
            done += at + len - from;
        }
        Ok(false)
    }

    pub fn set_times(&mut self, id: FileId, times: Times) -> Result<()> {
        self.require_space(0, true)?;
        self.operation(|w| {
            let mut inode = w.inode(id)?;
            for (field, value) in [(CREATED, times.created), (MODIFIED, times.modified), (ACCESSED, times.accessed)] {
                if let Some(v) = value {
                    put_u64(&mut inode, field, v as u64);
                }
            }
            w.files.put(&mut w.env, &key(id, INODE), &inode)
        })
    }

    /// Deletes a file, a symlink or an empty directory.
    pub fn remove(&mut self, dir: FileId, name: &str) -> Result<()> {
        self.require_space(0, true)?;
        self.operation(|w| w.remove_now(dir, name))
    }

    /// Whether [`Writer::remove`] would accept the entry.
    pub fn check_remove(&mut self, dir: FileId, name: &str) -> Result<()> {
        self.removable(dir, name).map(drop)
    }

    fn removable(&mut self, dir: FileId, name: &str) -> Result<(Found, Vec<u8>)> {
        self.directory(dir)?;
        let entry = self.find(dir, name)?.ok_or(Error::NotFound)?;
        if entry.id < FIRST_USER_ID {
            return Err(Error::unsupported("deleting a system file"));
        }
        let inode = self.inode(entry.id)?;
        let links = u32_at(&inode, LINKS)?;
        if entry.kind == FileKind::Directory {
            if links != 0 || !self.records(entry.id, DIR_ENTRY)?.is_empty() {
                return Err(Error::NotEmpty);
            }
        } else if links != 1 {
            return Err(Error::unsupported("deleting one of several hard links"));
        }
        Ok((entry, inode))
    }

    fn remove_now(&mut self, dir: FileId, name: &str) -> Result<()> {
        let (entry, inode) = self.removable(dir, name)?;
        self.unlink(dir, &entry.key)?;

        let stream = u64_at(&inode, PRIVATE_ID)?;
        if entry.kind != FileKind::Directory {
            self.drop_stream(stream)?;
        }
        for (k, v) in self.records(entry.id, XATTR)? {
            if u16_at(&v, 0)? & 1 != 0 {
                self.drop_stream(u64_at(&v, 4)?)?;
            }
            self.files.delete(&mut self.env, &k)?;
        }
        for (k, _) in self.records(entry.id, SIBLING_LINK)? {
            self.files.delete(&mut self.env, &key(u64_at(&k, 8)?, SIBLING_MAP))?;
            self.files.delete(&mut self.env, &k)?;
        }
        self.files.delete(&mut self.env, &key(entry.id, INODE))?;
        // Anything left would belong to a feature this code does not know.
        let rest = self.files.collect(&self.env, &key(entry.id, 0), &mut |k, _| head(k).0 == entry.id)?;
        if !rest.is_empty() {
            return Err(Error::unsupported("deleting a file with this kind of metadata"));
        }
        self.count(entry.kind, -1)
    }

    /// Renames or moves an entry. Unless `replace` allows deleting a file that is
    /// in the way, the new name may only exist as another spelling of the old one.
    pub fn rename(&mut self, dir: FileId, name: &str, new_dir: FileId, new_name: &str, replace: bool) -> Result<()> {
        self.require_space(0, true)?;
        self.operation(|w| w.rename_now(dir, name, new_dir, new_name, replace))
    }

    fn rename_now(&mut self, dir: FileId, name: &str, new_dir: FileId, new_name: &str, replace: bool) -> Result<()> {
        self.check_name(new_name)?;
        self.directory(dir)?;
        self.directory(new_dir)?;
        let entry = self.find(dir, name)?.ok_or(Error::NotFound)?;
        if entry.id < FIRST_USER_ID {
            return Err(Error::unsupported("renaming a system file"));
        }
        let in_the_way = self.find(new_dir, new_name)?.filter(|other| other.key != entry.key);
        if let Some(other) = &in_the_way {
            if !replace || other.kind == FileKind::Directory || entry.kind == FileKind::Directory {
                return Err(Error::AlreadyExists);
            }
            self.check_remove(new_dir, new_name)?;
        }
        // A directory must not end up inside itself.
        let mut above = new_dir;
        for _ in 0..4096 {
            if above == entry.id {
                return Err(Error::unsupported("moving a directory into itself"));
            }
            if above == ROOT_DIR {
                break;
            }
            above = u64_at(&self.inode(above)?, PARENT)?;
        }
        if above != ROOT_DIR {
            return Err(Error::corrupt("directory is not connected to the root"));
        }
        let mut inode = self.inode(entry.id)?;
        if !self.records(entry.id, SIBLING_LINK)?.is_empty() {
            return Err(Error::unsupported("renaming a file with hard links"));
        }
        let old = self.files.get(&self.env, &entry.key)?.ok_or(Error::NotFound)?;
        let (added, kind) = (u64_at(&old, 8)?, u16_at(&old, 16)? & 0xF);
        if in_the_way.is_some() {
            self.remove_now(new_dir, new_name)?;
        }
        self.unlink(dir, &entry.key)?;
        self.link(new_dir, new_name, entry.id, kind, if dir == new_dir { added } else { now() })?;
        put_u64(&mut inode, PARENT, new_dir);
        put_u64(&mut inode, CHANGED, now());
        let inode = with_field(&inode, FIELD_NAME, FIELD_NAME_FLAGS, Some(&c_string(new_name)))?;
        self.files.put(&mut self.env, &key(entry.id, INODE), &inode)
    }

    /// Makes all changes permanent as one step.
    pub fn commit(self) -> Result<()> {
        self.finish().map(drop)
    }

    /// Like [`Writer::commit`], and returns a writer for further changes.
    pub(crate) fn commit_and_continue(self) -> Result<Self> {
        let (dev, index, keep_times) = (self.env.container.dev.clone(), self.index, self.keep_times);
        let trees = self.finish()?;
        // Nothing cached by block may be kept, since freed blocks are used again.
        let mut next = Self::open(Arc::new(Container::open(dev)?), index)?;
        next.keep_times = keep_times;
        // Except for the trees, whose current nodes we know.
        for (tree, old) in [&mut next.files, &mut next.extents].into_iter().zip(trees) {
            tree.adopt(old);
        }
        Ok(next)
    }

    fn finish(mut self) -> Result<[EditTree; 2]> {
        if self.broken {
            return Err(Error::unsupported("committing after a failed change"));
        }
        if !self.is_dirty() {
            return Ok([self.files, self.extents]);
        }
        let env = &mut self.env;
        self.files.commit(env, Some(&mut self.omap))?;
        self.extents.commit(env, None)?;
        let omap = replace_omap(env, &mut self.omap, u64_at(&self.superblock, 128)?, true)?;

        let sb = &mut self.superblock;
        let add =
            |v: u64, delta: i64| v.checked_add_signed(delta).ok_or_else(|| Error::corrupt("bad volume block count"));
        put_u64(sb, 128, omap);
        put_u64(sb, 144, self.extents.root);
        let used = add(u64_at(sb, 88)?, env.volume_blocks)?;
        put_u64(sb, 88, used);
        let (allocated, freed) =
            (add(u64_at(sb, 224)?, env.data_allocated as i64)?, add(u64_at(sb, 232)?, env.data_freed as i64)?);
        put_u64(sb, 224, allocated);
        put_u64(sb, 232, freed);
        put_u64(sb, 256, now());
        record_modifier(sb, env.xid)?;

        // The volume superblock is itself found through the container's object map.
        let container = env.container.clone();
        let mut map = EditTree::open(env, Kind::Physical, container.omap_root, SUBTYPE_OMAP, compare_omap, false)?;
        forget_location(env, &mut map, self.volume_oid, false)?;
        let block = env.alloc_metadata(false)?;
        env.seal(sb, self.volume_oid);
        env.write_block(block, sb)?;
        map.put(env, &omap_key(self.volume_oid, env.xid), &omap_value(env.block_size, block))?;
        let map = replace_omap(env, &mut map, u64_at(&container.superblock, 160)?, false)?;
        self.env.commit(map)?;
        Ok([self.files, self.extents])
    }

    // ---- Names and directories ----

    fn check_name(&self, name: &str) -> Result<()> {
        let units = name.encode_utf16().count();
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) || units > MAX_NAME {
            return Err(Error::unsupported(format!("{name:?} as a file name")));
        }
        if !self.rules.can_hash(name) {
            return Err(Error::unsupported(format!("characters too new for this program in {name:?}")));
        }
        Ok(())
    }

    fn new_file_id(&mut self) -> Result<u64> {
        let id = u64_at(&self.superblock, 176)?;
        if !(FIRST_USER_ID..EXTENT_LEN_MASK).contains(&id) {
            return Err(Error::corrupt("bad next file id"));
        }
        put_u64(&mut self.superblock, 176, id + 1);
        Ok(id)
    }

    /// Checked position, length and first block of a file extent.
    fn file_extent(&self, k: &[u8], v: &[u8]) -> Result<(u64, u64, u64)> {
        let (at, len, block) = (u64_at(k, 8)?, u64_at(v, 0)? & LEN_MASK, u64_at(v, 8)?);
        let bs = self.env.block_size as u64;
        let aligned = at.is_multiple_of(bs) && len.is_multiple_of(bs);
        if !aligned || at.checked_add(len).is_none() || (block != 0 && !self.env.in_range(block, len / bs)) {
            return Err(Error::corrupt("bad file extent"));
        }
        Ok((at, len, block))
    }

    /// Checked first block, end and kind of a record in the extent tree.
    fn block_range(&self, k: &[u8], v: &[u8]) -> Result<(u64, u64, u64)> {
        let (first, packed) = (head(k).0, u64_at(v, 0)?);
        let blocks = packed & EXTENT_LEN_MASK;
        if head(k).1 != EXTENT || !self.env.in_range(first, blocks) {
            return Err(Error::corrupt("bad extent record"));
        }
        Ok((first, first + blocks, packed & !EXTENT_LEN_MASK))
    }

    fn inode(&mut self, id: u64) -> Result<Vec<u8>> {
        let inode = self.files.get(&self.env, &key(id, INODE))?.ok_or(Error::NotFound)?;
        slice(&inode, 0, FIELDS)?;
        Ok(inode)
    }

    /// The inode of a directory whose contents may be changed.
    fn directory(&mut self, id: u64) -> Result<Vec<u8>> {
        let inode = self.inode(id)?;
        if u16_at(&inode, MODE)? & 0o170000 != 0o040000 {
            return Err(Error::NotADirectory);
        }
        if u64_at(&inode, FLAGS)? & FLAG_DIR_STATS != 0 {
            return Err(Error::unsupported("changing a directory with size tracking"));
        }
        Ok(inode)
    }

    fn records(&mut self, id: u64, kind: u8) -> Result<Vec<Record>> {
        self.files.collect(&self.env, &key(id, kind), &mut |k, _| head(k) == (id, kind))
    }

    fn entry_key(&self, dir: u64, name: &str) -> Vec<u8> {
        let name = c_string(name);
        let hash = self.rules.hash(std::str::from_utf8(&name[..name.len() - 1]).unwrap());
        [key(dir, DIR_ENTRY), (hash << 10 | name.len() as u32).to_le_bytes().to_vec(), name].concat()
    }

    fn find(&mut self, dir: u64, name: &str) -> Result<Option<Found>> {
        let hash = self.rules.hash(name);
        let start = [key(dir, DIR_ENTRY), (hash << 10).to_le_bytes().to_vec()].concat();
        let candidates = self.files.collect(&self.env, &start, &mut |k, _| {
            head(k) == (dir, DIR_ENTRY) && u32_at(k, 8).is_ok_and(|v| v >> 10 == hash)
        })?;
        for (k, v) in candidates {
            if self.rules.equal(&text(slice(&k, 12, k.len() - 12)?)?, name) {
                let kind = match u16_at(&v, 16)? & 0xF {
                    4 => FileKind::Directory,
                    8 => FileKind::File,
                    10 => FileKind::Symlink,
                    _ => FileKind::Other,
                };
                return Ok(Some(Found { key: k, id: u64_at(&v, 0)?, kind }));
            }
        }
        Ok(None)
    }

    fn link(&mut self, dir: u64, name: &str, id: u64, kind: u16, added: u64) -> Result<()> {
        let mut entry = vec![0; 18];
        put_u64(&mut entry, 0, id);
        put_u64(&mut entry, 8, added);
        put_u16(&mut entry, 16, kind);
        let k = self.entry_key(dir, name);
        self.files.put(&mut self.env, &k, &entry)?;
        self.touch_dir(dir, 1)
    }

    fn unlink(&mut self, dir: u64, entry: &[u8]) -> Result<()> {
        self.files.delete(&mut self.env, entry)?;
        self.touch_dir(dir, -1)
    }

    fn touch_dir(&mut self, dir: u64, entries: i32) -> Result<()> {
        let mut inode = self.inode(dir)?;
        let count = u32_at(&inode, LINKS)?
            .checked_add_signed(entries)
            .ok_or_else(|| Error::corrupt("bad directory entry count"))?;
        put_u32(&mut inode, LINKS, count);
        let time = now();
        put_u64(&mut inode, MODIFIED, time);
        put_u64(&mut inode, CHANGED, time);
        self.files.put(&mut self.env, &key(dir, INODE), &inode)
    }

    fn count(&mut self, kind: FileKind, delta: i64) -> Result<()> {
        let at = match kind {
            FileKind::File => 184,
            FileKind::Directory => 192,
            FileKind::Symlink => 200,
            FileKind::Other => 208,
        };
        let n = u64_at(&self.superblock, at)?;
        put_u64(&mut self.superblock, at, n.checked_add_signed(delta).ok_or_else(|| Error::corrupt("bad file count"))?);
        Ok(())
    }

    // ---- File contents ----

    fn stream_for_writing(&mut self, id: u64) -> Result<Stream> {
        let inode = self.inode(id)?;
        if u16_at(&inode, MODE)? & 0o170000 != 0o100000 {
            return Err(Error::NotAFile);
        }
        if u32_at(&inode, BSD_FLAGS)? & UF_COMPRESSED != 0 {
            return Err(Error::unsupported("changing a compressed file; delete it and write a new one"));
        }
        let stream = u64_at(&inode, PRIVATE_ID)?;
        let size = field(&inode, FIELD_DSTREAM)?.map_or(Ok(0), |f| u64_at(&f, 0))?;
        if size >= 1 << 60 {
            return Err(Error::corrupt("bad file size"));
        }
        match self.files.get(&self.env, &key(stream, DSTREAM))? {
            // Two files can share one stream until either changes.
            Some(refs) if u32_at(&refs, 0)? > 1 => self.unshare(id, inode, stream, u32_at(&refs, 0)?, size),
            _ => Ok(Stream { id: stream, size }),
        }
    }

    /// Gives a file its own copy of a shared stream's extent list.
    fn unshare(&mut self, id: u64, mut inode: Vec<u8>, stream: u64, refs: u32, size: u64) -> Result<Stream> {
        let own = self.new_file_id()?;
        for (k, v) in self.records(stream, FILE_EXTENT)? {
            let (at, len, block) = self.file_extent(&k, &v)?;
            if block != 0 {
                self.change_refs(block, len / self.env.block_size as u64, 1)?;
            }
            self.files.put(&mut self.env, &key_with(own, FILE_EXTENT, at), &v)?;
        }
        self.files.put(&mut self.env, &key(stream, DSTREAM), &(refs - 1).to_le_bytes())?;
        self.files.put(&mut self.env, &key(own, DSTREAM), &1u32.to_le_bytes())?;
        put_u64(&mut inode, PRIVATE_ID, own);
        self.files.put(&mut self.env, &key(id, INODE), &inode)?;
        Ok(Stream { id: own, size })
    }

    /// Drops one reference to a stream, and the stream itself with the last one.
    fn drop_stream(&mut self, stream: u64) -> Result<()> {
        let k = key(stream, DSTREAM);
        let refs = self.files.get(&self.env, &k)?.map(|v| u32_at(&v, 0)).transpose()?;
        if let Some(refs @ 2..) = refs {
            return self.files.put(&mut self.env, &k, &(refs - 1).to_le_bytes());
        }
        self.punch(stream, 0, u64::MAX)?;
        if refs.is_some() {
            self.files.delete(&mut self.env, &k)?;
        }
        Ok(())
    }

    /// Writes up to [`PIECE`] bytes; `offset` is at most the current size.
    fn write_piece(&mut self, id: u64, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let stream = self.stream_for_writing(id)?;
        let bs = self.env.block_size as u64;
        let end = offset + data.len() as u64;
        let (first, last) = (offset - offset % bs, end.next_multiple_of(bs));

        // Whole blocks are written, so fetch what surrounds the new data.
        let mut buf = vec![0; (last - first) as usize];
        for block in [first, last - bs] {
            let covered = offset <= block && end >= (block + bs).min(stream.size);
            if block < stream.size && !covered {
                let valid = (stream.size - block).min(bs) as usize;
                let at = (block - first) as usize;
                buf[at..at + valid].copy_from_slice(&self.read_block(stream.id, block)?[..valid]);
            }
        }
        buf[(offset - first) as usize..][..data.len()].copy_from_slice(data);

        // Allocate before releasing, so that the old blocks are never reused here.
        let mut runs = Vec::new();
        let mut at = 0;
        while at < last - first {
            let (block, len) = self.env.alloc_data((last - first - at) / bs)?;
            let bytes = len * bs;
            self.env.write_block(block, &buf[at as usize..(at + bytes) as usize])?;
            runs.push((first + at, block, len));
            at += bytes;
        }
        let holes = self.punch(stream.id, first, last)?;
        for (logical, block, len) in runs {
            self.add_extent(stream.id, logical, block, len)?;
        }
        self.ensure_stream(stream.id)?;
        self.update_stream(id, stream.size.max(end), data.len() as u64, -(holes as i64))
    }

    fn ensure_stream(&mut self, stream: u64) -> Result<()> {
        let k = key(stream, DSTREAM);
        if self.files.get(&self.env, &k)?.is_none() {
            self.files.put(&mut self.env, &k, &1u32.to_le_bytes())?;
        }
        Ok(())
    }

    /// Records a new size, and by how many bytes the file's holes grew.
    fn update_stream(&mut self, id: u64, size: u64, written: u64, holes: i64) -> Result<()> {
        let mut inode = self.inode(id)?;
        let mut stream = field(&inode, FIELD_DSTREAM)?.unwrap_or_else(|| vec![0; 40]);
        slice(&stream, 0, 40)?;
        let total = u64_at(&stream, 24)?.saturating_add(written);
        put_u64(&mut stream, 0, size);
        put_u64(&mut stream, 8, size.next_multiple_of(self.env.block_size as u64));
        put_u64(&mut stream, 24, total);
        if !self.keep_times {
            let time = now();
            put_u64(&mut inode, MODIFIED, time);
            put_u64(&mut inode, CHANGED, time);
        }
        let generation = u32_at(&inode, GENERATION)?.wrapping_add(1);
        put_u32(&mut inode, GENERATION, generation);
        if holes != 0 {
            let before = field(&inode, FIELD_SPARSE)?.map_or(Ok(0), |f| u64_at(&f, 0))?;
            let sparse = before.saturating_add_signed(holes);
            let flags = u64_at(&inode, FLAGS)?;
            put_u64(&mut inode, FLAGS, if sparse == 0 { flags & !FLAG_SPARSE } else { flags | FLAG_SPARSE });
            let bytes = sparse.to_le_bytes();
            inode = with_field(&inode, FIELD_SPARSE, FIELD_SPARSE_FLAGS, (sparse != 0).then_some(&bytes))?;
        }
        let inode = with_field(&inode, FIELD_DSTREAM, FIELD_SYSTEM, Some(&stream))?;
        self.files.put(&mut self.env, &key(id, INODE), &inode)
    }

    fn read_block(&mut self, stream: u64, logical: u64) -> Result<Vec<u8>> {
        let bs = self.env.block_size;
        let mut buf = vec![0; bs];
        let found = self.files.floor(&self.env, &key_with(stream, FILE_EXTENT, logical))?;
        if let Some((k, v)) = found.filter(|(k, _)| head(k) == (stream, FILE_EXTENT)) {
            let (at, len, block) = self.file_extent(&k, &v)?;
            let skip = logical - at;
            if skip < len && block != 0 {
                self.env.container.read_data(&mut buf, block * bs as u64 + skip)?;
            }
        }
        Ok(buf)
    }

    /// Removes the block-aligned range `from..to` of a stream. Returns how many
    /// bytes of it were holes.
    fn punch(&mut self, stream: u64, from: u64, to: u64) -> Result<u64> {
        let bs = self.env.block_size as u64;
        let start = match self.files.floor(&self.env, &key_with(stream, FILE_EXTENT, from))? {
            Some((k, _)) if head(&k) == (stream, FILE_EXTENT) => k,
            _ => key_with(stream, FILE_EXTENT, from),
        };
        let touched = self.files.collect(&self.env, &start, &mut |k, _| {
            head(k) == (stream, FILE_EXTENT) && u64_at(k, 8).is_ok_and(|at| at < to)
        })?;
        let mut holes = 0;
        for (k, v) in touched {
            let (at, len, block) = self.file_extent(&k, &v)?;
            let end = at + len;
            let (cut_from, cut_to) = (at.max(from), end.min(to));
            if cut_from >= cut_to {
                continue;
            }
            self.files.delete(&mut self.env, &k)?;
            for (part, part_end) in [(at, cut_from), (cut_to, end)] {
                if part < part_end {
                    let mut value = v.clone();
                    put_u64(&mut value, 0, (part_end - part) | u64_at(&v, 0)? & !LEN_MASK);
                    if block != 0 {
                        put_u64(&mut value, 8, block + (part - at) / bs);
                    }
                    self.files.put(&mut self.env, &key_with(stream, FILE_EXTENT, part), &value)?;
                }
            }
            if block == 0 {
                holes += cut_to - cut_from;
            } else {
                self.change_refs(block + (cut_from - at) / bs, (cut_to - cut_from) / bs, -1)?;
            }
        }
        Ok(holes)
    }

    /// Adds newly allocated blocks to a stream, extending the previous extent if possible.
    fn add_extent(&mut self, stream: u64, logical: u64, block: u64, len: u64) -> Result<()> {
        let bs = self.env.block_size as u64;
        let (mut file_key, mut file_len) = (key_with(stream, FILE_EXTENT, logical), len * bs);
        let (mut first, mut blocks) = (block, len);
        let before = self.extents.floor(&self.env, &key(block, EXTENT))?;
        let file_before = self.files.floor(&self.env, &file_key)?.filter(|(k, _)| head(k) == (stream, FILE_EXTENT));
        if let (Some((ek, ev)), Some((fk, fv))) = (before, file_before) {
            let (e_first, e_end, kind) = self.block_range(&ek, &ev)?;
            let (f_at, f_len, f_block) = self.file_extent(&fk, &fv)?;
            let same_owner = kind == EXTENT_KIND_NEW && u64_at(&ev, 8)? == stream && u32_at(&ev, 16)? == 1;
            if same_owner && e_end == block && f_block != 0 && f_block + f_len / bs == block && f_at + f_len == logical
            {
                (first, blocks) = (e_first, block - e_first + len);
                (file_key, file_len) = (fk, f_len + len * bs);
            }
        }
        let start = if first == block { block } else { block - (file_len / bs - len) };
        self.put_extent(first, blocks, stream, 1, EXTENT_KIND_NEW)?;
        let mut value = vec![0; 24];
        put_u64(&mut value, 0, file_len);
        put_u64(&mut value, 8, start);
        self.files.put(&mut self.env, &file_key, &value)
    }

    fn put_extent(&mut self, first: u64, blocks: u64, owner: u64, refs: u32, kind: u64) -> Result<()> {
        let mut value = vec![0; 20];
        put_u64(&mut value, 0, blocks | kind);
        put_u64(&mut value, 8, owner);
        put_u32(&mut value, 16, refs);
        self.extents.put(&mut self.env, &key(first, EXTENT), &value)
    }

    /// Adjusts how many files use each block of a range; at zero they are freed.
    fn change_refs(&mut self, mut first: u64, blocks: u64, delta: i32) -> Result<()> {
        let end = first + blocks;
        while first < end {
            let missing = || Error::corrupt(format!("block {first} belongs to no extent"));
            let (k, v) = self.extents.floor(&self.env, &key(first, EXTENT))?.ok_or_else(missing)?;
            let (e_first, e_end, kind) = self.block_range(&k, &v)?;
            let (owner, refs) = (u64_at(&v, 8)?, u32_at(&v, 16)?);
            if e_end <= first {
                return Err(missing());
            }
            let stop = e_end.min(end);
            let refs_after = refs.checked_add_signed(delta).ok_or_else(|| Error::corrupt("bad extent use count"))?;
            self.extents.delete(&mut self.env, &k)?;
            for (from, to, refs) in [(e_first, first, refs), (first, stop, refs_after), (stop, e_end, refs)] {
                if from < to && refs > 0 {
                    self.put_extent(from, to - from, owner, refs, kind)?;
                }
            }
            if refs_after == 0 {
                self.env.free_data(first, stop - first)?;
            }
            first = stop;
        }
        Ok(())
    }
}

fn c_string(s: &str) -> Vec<u8> {
    [s.as_bytes(), &[0]].concat()
}

/// Writes an object map's changed tree and a new header block for it.
fn replace_omap(env: &mut Env, tree: &mut EditTree, header: u64, in_volume: bool) -> Result<u64> {
    let mut b = env.container.object(header)?.to_vec();
    tree.commit(env, None)?;
    env.free_metadata(header, in_volume)?;
    let block = env.alloc_metadata(in_volume)?;
    put_u64(&mut b, 48, tree.root);
    env.seal(&mut b, block);
    env.write_block(block, &b)?;
    Ok(block)
}

/// Keeps the volume's history of which software changed it, newest first.
fn record_modifier(sb: &mut [u8], xid: u64) -> Result<()> {
    const START: usize = 320;
    const ENTRY: usize = 48;
    const COUNT: usize = 8;
    let mut entry = [0; ENTRY];
    let id = concat!("apfs-windows ", env!("CARGO_PKG_VERSION")).as_bytes();
    entry[..id.len()].copy_from_slice(id);
    put_u64(&mut entry, 32, now());
    put_u64(&mut entry, 40, xid);
    if sb[START..START + 32] != entry[..32] {
        sb.copy_within(START..START + ENTRY * (COUNT - 1), START + ENTRY);
    }
    sb[START..START + ENTRY].copy_from_slice(&entry);
    Ok(())
}

/// Reads one extended field of an inode.
fn field(inode: &[u8], kind: u8) -> Result<Option<Vec<u8>>> {
    Ok(fields(inode)?.into_iter().find(|f| f.0 == kind).map(|f| f.2))
}

/// Extended fields as (type, flags, data).
fn fields(inode: &[u8]) -> Result<Vec<(u8, u8, Vec<u8>)>> {
    if inode.len() <= FIELDS {
        return Ok(Vec::new());
    }
    let count = u16_at(inode, FIELDS)? as usize;
    let mut data = FIELDS + 4 + count * 4;
    (0..count)
        .map(|i| {
            let f = slice(inode, FIELDS + 4 + i * 4, 4)?;
            let len = u16_at(f, 2)? as usize;
            let value = slice(inode, data, len)?.to_vec();
            data += len.next_multiple_of(8);
            Ok((f[0], f[1], value))
        })
        .collect()
}

/// Returns the inode with one extended field replaced, added or removed.
fn with_field(inode: &[u8], kind: u8, flags: u8, value: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut all = fields(inode)?;
    match (all.iter_mut().find(|f| f.0 == kind), value) {
        (Some(f), Some(v)) => f.2 = v.to_vec(),
        (None, Some(v)) => all.push((kind, flags, v.to_vec())),
        (_, None) => all.retain(|f| f.0 != kind),
    }
    let mut out = inode[..FIELDS].to_vec();
    let used: usize = all.iter().map(|f| f.2.len().next_multiple_of(8)).sum();
    out.extend((all.len() as u16).to_le_bytes());
    out.extend((used as u16).to_le_bytes());
    for (kind, flags, v) in &all {
        out.extend([*kind, *flags]);
        out.extend((v.len() as u16).to_le_bytes());
    }
    for (_, _, v) in &all {
        out.extend(v);
        out.resize(out.len() + v.len().next_multiple_of(8) - v.len(), 0);
    }
    Ok(out)
}

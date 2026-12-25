//! One transaction on a container, from the last checkpoint to a new one.
//!
//! Everything new goes to free blocks. The previous checkpoint stays valid
//! until the new superblock is on disk, so an interruption at any point leaves
//! either the old state or the new one.

use std::{collections::HashSet, sync::Arc};

use vfs_core::{Error, Result};

use crate::{
    bytes::{put_u32, put_u64, slice, u32_at, u64_at},
    container::{fletcher64, Container},
    space::{Ephemeral, Space},
};

const TYPE_CHECKPOINT_MAP: u32 = 0x4000_000C;
const MAP_ENTRY: usize = 40;

/// Shared state of the trees being edited.
pub struct Env {
    pub container: Arc<Container>,
    pub xid: u64,
    pub block_size: usize,
    space: Space,
    space_oid: u64,
    objects: Vec<Ephemeral>,
    next_oid: u64,
    /// Blocks allocated by this transaction, which nothing on disk refers to yet.
    fresh: HashSet<u64>,
    /// Change in the number of blocks the volume uses.
    pub volume_blocks: i64,
    pub data_allocated: u64,
    pub data_freed: u64,
    /// Counts changes, to notice operations that failed half-way.
    pub changes: u64,
}

/// Fills in an object's id, transaction and checksum.
pub fn seal(block: &mut [u8], oid: u64, xid: u64) {
    put_u64(block, 8, oid);
    put_u64(block, 16, xid);
    let sum = fletcher64(&block[8..]);
    put_u64(block, 0, sum);
}

/// A run of blocks used as a ring within the checkpoint areas.
struct Ring {
    base: u64,
    blocks: u32,
    next: u32,
}

impl Ring {
    fn block(&self, i: u32) -> u64 {
        self.base + ((self.next + i) % self.blocks) as u64
    }
}

impl Env {
    pub fn begin(container: Arc<Container>) -> Result<Self> {
        let sb = &container.superblock;
        // Features we do not know could be broken by writing.
        if u64_at(sb, 56)? != 0 || u64_at(sb, 64)? != 2 || u32_at(sb, 108)? & 0x8000_0000 != 0 {
            return Err(Error::unsupported("writing to a container with these features"));
        }
        let xid = container.xid + 1;
        let objects = read_objects(&container)?;
        let space_oid = u64_at(sb, 152)?;
        Ok(Self {
            space: Space::open(&container, &objects, space_oid, xid)?,
            space_oid,
            objects,
            xid,
            next_oid: u64_at(sb, 88)?.min(1 << 60),
            block_size: container.block_size() as usize,
            fresh: HashSet::new(),
            volume_blocks: 0,
            data_allocated: 0,
            data_freed: 0,
            changes: 0,
            container,
        })
    }

    pub fn seal(&self, block: &mut [u8], oid: u64) {
        seal(block, oid, self.xid);
    }

    pub fn in_range(&self, first: u64, blocks: u64) -> bool {
        first.checked_add(blocks).is_some_and(|end| end <= self.container.block_count())
    }

    pub fn new_oid(&mut self) -> u64 {
        self.changes += 1;
        self.next_oid += 1;
        self.next_oid - 1
    }

    pub fn has_room(&self, blocks: u64, frees_space: bool) -> bool {
        self.space.has_room(blocks, frees_space)
    }

    pub fn alloc_metadata(&mut self, in_volume: bool) -> Result<u64> {
        let (block, _) = self.space.alloc(&self.container, 1, false)?;
        self.changes += 1;
        self.fresh.insert(block);
        self.volume_blocks += in_volume as i64;
        Ok(block)
    }

    pub fn free_metadata(&mut self, block: u64, in_volume: bool) -> Result<()> {
        self.volume_blocks -= in_volume as i64;
        self.release(block, 1)
    }

    pub fn alloc_data(&mut self, want: u64) -> Result<(u64, u64)> {
        let (first, len) = self.space.alloc(&self.container, want, true)?;
        self.changes += 1;
        self.fresh.extend(first..first + len);
        self.volume_blocks += len as i64;
        self.data_allocated += len;
        Ok((first, len))
    }

    pub fn free_data(&mut self, first: u64, len: u64) -> Result<()> {
        self.volume_blocks -= len as i64;
        self.data_freed += len;
        self.release(first, len)
    }

    fn release(&mut self, first: u64, len: u64) -> Result<()> {
        self.changes += 1;
        for block in first..first + len {
            if self.fresh.remove(&block) {
                self.space.undo_alloc(&self.container, block, 1)?;
            } else {
                self.space.free(block, 1);
            }
        }
        Ok(())
    }

    /// Whether enough has been changed that this transaction should end soon.
    pub fn should_commit(&self) -> bool {
        self.fresh.len() * self.block_size >= 2 << 30 || self.space.is_crowded()
    }

    pub fn write_block(&self, block: u64, data: &[u8]) -> Result<()> {
        // The one rule everything rests on: never overwrite what is in use.
        if !self.fresh.contains(&block) {
            return Err(Error::corrupt(format!("refusing to overwrite block {block}")));
        }
        self.container.dev.write_at(data, block * self.block_size as u64)
    }

    /// Writes the new checkpoint. `omap` is the container's object map.
    pub fn commit(self, omap: u64) -> Result<()> {
        let c = &*self.container;
        let bs = self.block_size as u64;
        let mut next_oid = self.next_oid;
        let mut objects = self.space.commit(c, self.objects, self.space_oid, &mut next_oid)?;

        let mut sb = c.superblock.clone();
        let field = |sb: &[u8], o| u32_at(sb, o);
        let desc = Ring { base: u64_at(&sb, 112)?, blocks: field(&sb, 104)?, next: field(&sb, 128)? };
        let data = Ring { base: u64_at(&sb, 120)?, blocks: field(&sb, 108)?, next: field(&sb, 132)? };
        let (old_desc_len, old_data_len) = (field(&sb, 140)?, field(&sb, 148)?);
        let valid = |r: &Ring| {
            r.next < r.blocks && r.base.checked_add(r.blocks as u64).is_some_and(|end| end <= c.block_count())
        };
        if !valid(&desc) || !valid(&data) || old_desc_len > desc.blocks || old_data_len > data.blocks {
            return Err(Error::corrupt("bad checkpoint position"));
        }

        let size_of = |o: &Ephemeral| (o.data.len() / self.block_size) as u32;
        let data_len: u32 = objects.iter().map(size_of).sum();
        let per_map = (self.block_size - 40) / MAP_ENTRY;
        let maps = objects.len().div_ceil(per_map) as u32;
        // The previous checkpoint must survive until this one is complete.
        if data_len + old_data_len > data.blocks || maps + 1 + old_desc_len > desc.blocks {
            return Err(Error::unsupported("checkpoint area too small"));
        }
        avoid_wrapping(&mut objects, data.blocks - data.next, size_of)?;

        let mut entries = Vec::new();
        let mut at = 0;
        for o in &mut objects {
            seal(&mut o.data, o.oid, self.xid);
            let block = data.block(at);
            c.dev.write_at(&o.data, block * bs)?;
            at += size_of(o);
            let mut e = o.data[24..32].to_vec(); // type and subtype
            e.extend((o.data.len() as u32).to_le_bytes());
            e.extend([0; 4]);
            for v in [o.fs_oid, o.oid, block] {
                e.extend(v.to_le_bytes());
            }
            entries.push(e);
        }
        for (i, part) in entries.chunks(per_map).enumerate() {
            let mut map = vec![0; self.block_size];
            put_u32(&mut map, 24, TYPE_CHECKPOINT_MAP);
            put_u32(&mut map, 32, (i as u32 + 1 == maps) as u32); // "last map" flag
            put_u32(&mut map, 36, part.len() as u32);
            for (j, e) in part.iter().enumerate() {
                map[40 + j * MAP_ENTRY..][..MAP_ENTRY].copy_from_slice(e);
            }
            let block = desc.block(i as u32);
            seal(&mut map, block, self.xid);
            c.dev.write_at(&map, block * bs)?;
        }
        c.dev.flush()?;

        put_u64(&mut sb, 88, next_oid);
        put_u64(&mut sb, 96, self.xid + 1);
        put_u32(&mut sb, 128, (desc.next + maps + 1) % desc.blocks);
        put_u32(&mut sb, 132, (data.next + data_len) % data.blocks);
        put_u32(&mut sb, 136, desc.next);
        put_u32(&mut sb, 140, maps + 1);
        put_u32(&mut sb, 144, data.next);
        put_u32(&mut sb, 148, data_len);
        put_u64(&mut sb, 160, omap);
        let oid = u64_at(&sb, 8)?;
        seal(&mut sb, oid, self.xid);
        // This single block makes the transaction real.
        c.dev.write_at(&sb, desc.block(maps) * bs)?;
        c.dev.flush()?;
        // A convenience copy; readers look for the newest one above.
        c.dev.write_at(&sb, 0)?;
        c.dev.flush()
    }
}

/// Objects are contiguous, so none may cross the end of the ring. Moves
/// single-block objects forward to fill the space up to the end.
fn avoid_wrapping(objects: &mut [Ephemeral], room: u32, size_of: impl Fn(&Ephemeral) -> u32) -> Result<()> {
    let mut used = 0;
    for i in 0..objects.len() {
        if used < room && used + size_of(&objects[i]) > room {
            let filler = (i..objects.len())
                .find(|&j| size_of(&objects[j]) == 1)
                .ok_or_else(|| Error::unsupported("this checkpoint layout"))?;
            objects.swap(i, filler);
        }
        used += size_of(&objects[i]);
    }
    Ok(())
}

/// Reads the objects that live in the checkpoint rather than on fixed blocks.
fn read_objects(c: &Container) -> Result<Vec<Ephemeral>> {
    let sb = &c.superblock;
    let bs = c.block_size() as u64;
    let (blocks, base) = (u32_at(sb, 104)?, u64_at(sb, 112)?);
    let (index, len) = (u32_at(sb, 136)?, u32_at(sb, 140)?);
    let end = base.checked_add(blocks as u64);
    if index >= blocks || !(2..=blocks).contains(&len) || end.is_none_or(|end| end > c.block_count()) {
        return Err(Error::corrupt("bad checkpoint position"));
    }
    let mut objects = Vec::new();
    for i in 0..len - 1 {
        let map = read_checked(c, base + ((index + i) % blocks) as u64, bs)?;
        if u32_at(&map, 24)? != TYPE_CHECKPOINT_MAP || u64_at(&map, 16)? != c.xid {
            return Err(Error::corrupt("bad checkpoint map"));
        }
        for j in 0..u32_at(&map, 36)? as usize {
            let e = slice(&map, 40 + j * MAP_ENTRY, MAP_ENTRY)?;
            let size = u32_at(e, 8)? as u64;
            if size == 0 || !size.is_multiple_of(bs) || size > 1 << 24 {
                return Err(Error::corrupt("bad checkpoint object"));
            }
            let (fs_oid, oid) = (u64_at(e, 16)?, u64_at(e, 24)?);
            let data = read_checked(c, u64_at(e, 32)?, size)?;
            if u64_at(&data, 8)? != oid {
                return Err(Error::corrupt("bad checkpoint object"));
            }
            objects.push(Ephemeral { oid, fs_oid, data });
        }
    }
    Ok(objects)
}

fn read_checked(c: &Container, block: u64, size: u64) -> Result<Vec<u8>> {
    let mut b = vec![0; size as usize];
    let offset = block.checked_mul(c.block_size() as u64).ok_or_else(|| Error::corrupt("block number out of range"))?;
    c.dev.read_at(&mut b, offset)?;
    crate::container::checksum_ok(&b)
        .then_some(b)
        .ok_or_else(|| Error::corrupt(format!("bad checksum in block {block}")))
}

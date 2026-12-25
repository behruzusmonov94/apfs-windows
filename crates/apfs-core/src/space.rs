//! The space manager: which blocks are free.
//!
//! One bitmap covers each 32768-block "chunk". Bitmaps and the chunk-info blocks
//! that point to them live in a small "internal pool" with a bitmap of its own,
//! and are themselves replaced rather than overwritten. Blocks freed by a
//! transaction wait in a queue until no checkpoint worth keeping needs them.

use std::collections::BTreeMap;

use vfs_core::{Error, Result};

use crate::{
    bytes::{put_u16, put_u32, put_u64, slice, u16_at, u32_at, u64_at},
    container::{checksum_ok, Container},
    txn::seal,
    write_tree::{encode_node, Record},
};

const POOL: usize = 0;
const MAIN: usize = 1;
const QUEUES: usize = 200;
const NO_INDEX: u16 = u16::MAX;
/// Kept back from file data so that deleting still works on a full disk.
const RESERVE: u64 = 512;
/// Prefer runs of at least this many blocks for file data.
const GOOD_RUN: u64 = 64;
/// The pool's free queue holds little over a hundred entries, and every changed
/// chunk may add two. These limits bound the chunks changed by releasing old
/// blocks and by the transaction itself (checked between operations).
const MAX_RELEASED_CHUNKS: usize = 24;
const MAX_CHANGED_CHUNKS: usize = MAX_RELEASED_CHUNKS + 16;
/// The same for the main free queue, which holds over a thousand entries.
const MAX_QUEUED: usize = 600;

/// An in-memory object that is written out with every checkpoint.
#[derive(Clone)]
pub struct Ephemeral {
    pub oid: u64,
    pub fs_oid: u64,
    pub data: Vec<u8>,
}

struct Chunk {
    first: u64,
    blocks: u64,
    free: u64,
    /// Block holding the bitmap; 0 means everything is free.
    bitmap_block: u64,
    /// Loaded when first needed.
    bitmap: Option<Vec<u8>>,
    dirty: bool,
}

/// Freed ranges by (transaction, first block).
type Queue = BTreeMap<(u64, u64), u64>;

pub struct Space {
    /// `spaceman_phys`.
    sm: Vec<u8>,
    block_size: usize,
    xid: u64,
    chunks: Vec<Chunk>,
    chunks_per_info: usize,
    info_blocks: Vec<u64>,
    pool_base: u64,
    pool_blocks: u64,
    pool_bitmap: Vec<u8>,
    pool_dirty: Vec<bool>,
    queues: [Queue; 2],
    cursor: u64,
    free: u64,
    changed_chunks: usize,
    /// No good runs are left, so do not search for them again.
    fragmented: bool,
    /// Queue entries that were there from the start.
    inherited: usize,
}

fn bit(map: &[u8], i: u64) -> bool {
    map[(i / 8) as usize] & (1 << (i % 8)) != 0
}

fn read_block(c: &Container, block: u64) -> Result<Vec<u8>> {
    let mut b = vec![0; c.block_size() as usize];
    let offset = block.checked_mul(b.len() as u64).ok_or_else(|| Error::corrupt("block number out of range"))?;
    c.dev.read_at(&mut b, offset)?;
    Ok(b)
}

fn read_object(c: &Container, block: u64) -> Result<Vec<u8>> {
    let b = read_block(c, block)?;
    checksum_ok(&b).then_some(b).ok_or_else(|| Error::corrupt(format!("bad checksum in block {block}")))
}

impl Space {
    /// Loads the state of the last checkpoint and releases blocks that only
    /// older checkpoints used. `xid` is the transaction about to be written.
    pub fn open(c: &Container, objects: &[Ephemeral], oid: u64, xid: u64) -> Result<Self> {
        let find = |oid: u64| {
            objects
                .iter()
                .find(|o| o.oid == oid)
                .map(|o| &o.data)
                .ok_or_else(|| Error::corrupt("missing checkpoint object"))
        };
        let sm = find(oid)?.clone();
        let block_size = c.block_size() as usize;
        let field = |o| u32_at(&sm, o).map(|v| v as usize);
        if field(32)? != block_size || field(48 + 20)? != 0 || u64_at(&sm, 96)? != 0 {
            return Err(Error::unsupported("writing to a container this large or of this layout"));
        }
        let (info_count, chunk_count) = (field(48 + 16)?, u64_at(&sm, 56)? as usize);
        let chunks_per_info = field(40)?;
        let addresses = field(48 + 32)?;
        let (bitmaps, ring) = (field(160)?, field(164)?);
        // Every table must lie within the object.
        for (start, count, size) in
            [(addresses, info_count, 8), (field(324)?, bitmaps, 8), (field(328)?, bitmaps, 2), (field(332)?, ring, 2)]
        {
            if start < 340 || count > sm.len() || start + count * size > sm.len() {
                return Err(Error::corrupt("bad space manager"));
            }
        }
        let in_range = |first: u64, n: u64| first.checked_add(n).is_some_and(|end| end <= c.block_count());
        let (pool_base, pool_blocks) = (u64_at(&sm, 176)?, u64_at(&sm, 152)?);
        if !in_range(pool_base, pool_blocks)
            || !in_range(u64_at(&sm, 168)?, ring as u64)
            || ring >= NO_INDEX as usize
            || chunks_per_info == 0
        {
            return Err(Error::corrupt("bad space manager"));
        }
        let mut info_blocks = Vec::new();
        let mut chunks = Vec::new();
        for i in 0..info_count {
            let block = u64_at(&sm, addresses + i * 8)?;
            let info = read_object(c, block)?;
            for j in 0..u32_at(&info, 36)? as usize {
                let e = slice(&info, 40 + j * 32, 32)?;
                let blocks = u32_at(e, 16)? as u64 & 0xF_FFFF;
                if blocks > block_size as u64 * 8 || !in_range(u64_at(e, 8)?, blocks) {
                    return Err(Error::corrupt("bad allocation chunk"));
                }
                chunks.push(Chunk {
                    first: u64_at(e, 8)?,
                    blocks,
                    free: u32_at(e, 20)? as u64 & 0xF_FFFF,
                    bitmap_block: u64_at(e, 24)?,
                    bitmap: None,
                    dirty: false,
                });
            }
            info_blocks.push(block);
        }
        let expected_first = |i: usize| i as u64 * block_size as u64 * 8;
        if chunks.len() != chunk_count || chunks.iter().enumerate().any(|(i, ch)| ch.first != expected_first(i)) {
            return Err(Error::corrupt("bad allocation chunks"));
        }

        if pool_blocks > (bitmaps * block_size * 8) as u64 {
            return Err(Error::corrupt("bad internal pool"));
        }
        let mut pool_bitmap = Vec::new();
        for i in 0..bitmaps {
            let index = u16_at(&sm, field(328)? + i * 2)?;
            if index as usize >= ring {
                return Err(Error::corrupt("bad internal pool bitmap"));
            }
            pool_bitmap.extend(read_block(c, u64_at(&sm, 168)? + index as u64)?);
        }

        let mut queues = [Queue::new(), Queue::new()];
        for (i, queue) in queues.iter_mut().enumerate() {
            let root = u64_at(&sm, QUEUES + i * 40 + 8)?;
            if root != 0 {
                read_queue(&find, root, true, queue, 0)?;
            }
            if queue.iter().any(|(&(_, first), &len)| !in_range(first, len)) {
                return Err(Error::corrupt("bad free queue"));
            }
        }

        let mut space = Self {
            block_size,
            xid,
            chunks,
            chunks_per_info,
            info_blocks,
            pool_base,
            pool_blocks,
            pool_bitmap,
            pool_dirty: vec![false; bitmaps],
            queues,
            cursor: 0,
            free: 0,
            changed_chunks: 0,
            fragmented: false,
            inherited: 0,
            sm,
        };
        space.free = space.chunks.iter().map(|ch| ch.free).sum();
        space.release_old(c)?;
        space.inherited = space.queues[MAIN].len();
        Ok(space)
    }

    /// The last checkpoint does not use blocks freed up to and including it.
    fn release_old(&mut self, c: &Container) -> Result<()> {
        for (i, queue) in std::mem::take(&mut self.queues).into_iter().enumerate() {
            for ((freed_in, first), len) in queue {
                if freed_in >= self.xid {
                    return Err(Error::corrupt("free queue entry from the future"));
                }
                if i == MAIN && self.changed_chunks >= MAX_RELEASED_CHUNKS {
                    // The rest can wait for the next transaction.
                    self.queues[MAIN].insert((freed_in, first), len);
                    continue;
                }
                for block in first..first.saturating_add(len) {
                    if i == POOL {
                        let n = block.wrapping_sub(self.pool_base);
                        if n >= self.pool_blocks || !bit(&self.pool_bitmap, n) {
                            return Err(Error::corrupt("bad entry in the internal pool's free queue"));
                        }
                        self.set_pool_bit(n, false);
                    } else {
                        self.mark(c, block, false)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn set_pool_bit(&mut self, n: u64, used: bool) {
        let mask = 1 << (n % 8);
        let byte = &mut self.pool_bitmap[(n / 8) as usize];
        *byte = if used { *byte | mask } else { *byte & !mask };
        self.pool_dirty[n as usize / (self.block_size * 8)] = true;
    }

    fn load(&mut self, c: &Container, i: usize) -> Result<&mut Chunk> {
        let block_size = self.block_size;
        let chunk = self.chunks.get_mut(i).ok_or_else(|| Error::corrupt("block number out of range"))?;
        if chunk.bitmap.is_none() {
            let bitmap = if chunk.bitmap_block == 0 { vec![0; block_size] } else { read_block(c, chunk.bitmap_block)? };
            let free = (0..chunk.blocks).filter(|&n| !bit(&bitmap, n)).count() as u64;
            if free != chunk.free {
                return Err(Error::corrupt("allocation bitmap does not match its free count"));
            }
            chunk.bitmap = Some(bitmap);
        }
        Ok(chunk)
    }

    /// Changes one block's state, refusing to allocate or free anything twice.
    fn mark(&mut self, c: &Container, block: u64, used: bool) -> Result<()> {
        let per_chunk = self.block_size as u64 * 8;
        let chunk = self.load(c, (block / per_chunk) as usize)?;
        let n = block % per_chunk;
        let map = chunk.bitmap.as_mut().unwrap();
        if n >= chunk.blocks || bit(map, n) == used {
            return Err(Error::corrupt(format!("block {block} is already {}", if used { "in use" } else { "free" })));
        }
        map[(n / 8) as usize] ^= 1 << (n % 8);
        let newly_changed = !std::mem::replace(&mut chunk.dirty, true);
        let delta = if used { -1 } else { 1 };
        chunk.free = chunk.free.wrapping_add_signed(delta);
        self.free = self.free.wrapping_add_signed(delta);
        self.changed_chunks += newly_changed as usize;
        Ok(())
    }

    /// Whether the transaction should end before a queue or the pool gets full.
    pub fn is_crowded(&self) -> bool {
        self.changed_chunks >= MAX_CHANGED_CHUNKS || self.queues[MAIN].len() >= self.inherited + MAX_QUEUED
    }

    /// Whether `blocks` are free besides the reserve. Changes that free space
    /// may use most of the reserve, or a full disk could never be cleaned up.
    pub fn has_room(&self, blocks: u64, frees_space: bool) -> bool {
        self.free >= blocks.saturating_add(if frees_space { RESERVE / 4 } else { RESERVE })
    }

    /// Allocates a run of up to `want` blocks. Callers check `has_room` before an
    /// operation; this only keeps file data from taking what a commit needs.
    pub fn alloc(&mut self, c: &Container, want: u64, for_data: bool) -> Result<(u64, u64)> {
        if self.free < want.saturating_add(if for_data { RESERVE / 8 } else { 0 }) {
            return Err(Error::NoSpace);
        }
        // Look for a good run from the cursor on, then settle for anything.
        for minimum in [want.min(GOOD_RUN), 1] {
            if minimum > 1 && self.fragmented {
                continue;
            }
            let per_chunk = self.block_size as u64 * 8;
            let start = (self.cursor / per_chunk) as usize;
            for step in 0..=self.chunks.len() {
                let i = (start + step) % self.chunks.len();
                if self.chunks[i].free < minimum {
                    continue;
                }
                let from = if step == 0 { self.cursor % per_chunk } else { 0 };
                let chunk = self.load(c, i)?;
                let (first, blocks) = (chunk.first, chunk.blocks);
                if let Some((n, len)) = find_run(chunk.bitmap.as_ref().unwrap(), from, blocks, minimum, want) {
                    for block in first + n..first + n + len {
                        self.mark(c, block, true)?;
                    }
                    self.cursor = first + n + len;
                    return Ok((first + n, len));
                }
            }
            self.fragmented = true;
        }
        Err(Error::NoSpace)
    }

    /// Gives back blocks allocated by this same transaction.
    pub fn undo_alloc(&mut self, c: &Container, first: u64, len: u64) -> Result<()> {
        (first..first + len).try_for_each(|b| self.mark(c, b, false))
    }

    /// Queues blocks that the previous checkpoint still uses.
    pub fn free(&mut self, first: u64, len: u64) {
        queue_range(&mut self.queues[MAIN], self.xid, first, len);
    }

    fn alloc_pool(&mut self) -> Result<u64> {
        let n = (0..self.pool_blocks).find(|&n| !bit(&self.pool_bitmap, n)).ok_or(Error::NoSpace)?;
        self.set_pool_bit(n, true);
        Ok(self.pool_base + n)
    }

    /// Writes bitmaps and chunk infos, and returns the checkpoint objects that
    /// replace the old space manager and queues. Nothing may be allocated after this.
    pub fn commit(
        mut self,
        c: &Container,
        mut objects: Vec<Ephemeral>,
        oid: u64,
        next_oid: &mut u64,
    ) -> Result<Vec<Ephemeral>> {
        let bs = self.block_size as u64;
        let mut changed_infos = vec![false; self.info_blocks.len()];
        for i in 0..self.chunks.len() {
            if !self.chunks[i].dirty {
                continue;
            }
            let block = self.alloc_pool()?;
            let chunk = &mut self.chunks[i];
            c.dev.write_at(chunk.bitmap.as_ref().unwrap(), block * bs)?;
            let old = std::mem::replace(&mut chunk.bitmap_block, block);
            if old != 0 {
                queue_range(&mut self.queues[POOL], self.xid, old, 1);
            }
            changed_infos[i / self.chunks_per_info] = true;
        }
        let addresses = u32_at(&self.sm, 48 + 32)? as usize;
        for i in (0..changed_infos.len()).filter(|&i| changed_infos[i]) {
            let old = self.info_blocks[i];
            let mut info = read_object(c, old)?;
            let first = i * self.chunks_per_info;
            for (j, chunk) in self.chunks[first..].iter().take(self.chunks_per_info).enumerate() {
                if chunk.dirty {
                    let e = 40 + j * 32;
                    put_u64(&mut info, e, self.xid);
                    // The upper bits of the count are flags.
                    let flags = u32_at(&info, e + 20)? & !0xF_FFFF;
                    put_u32(&mut info, e + 20, flags | chunk.free as u32);
                    put_u64(&mut info, e + 24, chunk.bitmap_block);
                }
            }
            let block = self.alloc_pool()?;
            seal(&mut info, block, self.xid);
            c.dev.write_at(&info, block * bs)?;
            queue_range(&mut self.queues[POOL], self.xid, old, 1);
            put_u64(&mut self.sm, addresses + i * 8, block);
        }
        self.write_pool_bitmaps(c)?;
        put_u64(&mut self.sm, 48 + 24, self.free);

        for (i, queue) in self.queues.iter().enumerate() {
            let at = QUEUES + i * 40;
            let root = u64_at(&self.sm, at + 8)?;
            if root == 0 {
                if queue.is_empty() {
                    continue;
                }
                return Err(Error::unsupported("container without a free queue"));
            }
            put_u64(&mut self.sm, at, queue.values().sum());
            put_u64(&mut self.sm, at + 16, queue.keys().next().map_or(0, |k| k.0));
            write_queue(&mut objects, queue, root, u16_at(&self.sm, at + 24)? as usize, self.block_size, next_oid)?;
        }
        let sm = objects.iter_mut().find(|o| o.oid == oid).ok_or_else(|| Error::corrupt("missing space manager"))?;
        sm.data = self.sm;
        Ok(objects)
    }

    /// Pool bitmaps rotate through a ring: take the oldest slot, retire the current one.
    fn write_pool_bitmaps(&mut self, c: &Container) -> Result<()> {
        let sm = &mut self.sm;
        let base = u64_at(sm, 168)?;
        let ring = u32_at(sm, 164)? as u16;
        let (xids, current, next) = (u32_at(sm, 324)? as usize, u32_at(sm, 328)? as usize, u32_at(sm, 332)? as usize);
        for (i, map) in self.pool_bitmap.chunks_exact(self.block_size).enumerate() {
            if !self.pool_dirty[i] {
                continue;
            }
            let (head, tail) = (u16_at(sm, 320)?, u16_at(sm, 322)?);
            let old = u16_at(sm, current + i * 2)?;
            let second = if head < ring { u16_at(sm, next + head as usize * 2)? } else { NO_INDEX };
            if second >= ring || tail >= ring {
                return Err(Error::corrupt("bad internal pool bitmap ring"));
            }
            put_u16(sm, 320, second);
            put_u16(sm, next + head as usize * 2, NO_INDEX);
            put_u16(sm, next + tail as usize * 2, old);
            put_u16(sm, next + old as usize * 2, NO_INDEX);
            put_u16(sm, 322, old);
            put_u16(sm, current + i * 2, head);
            put_u64(sm, xids + i * 8, self.xid);
            c.dev.write_at(map, (base + head as u64) * self.block_size as u64)?;
        }
        Ok(())
    }
}

/// First run of at least `minimum` clear bits in `from..end`, cut to `want`.
fn find_run(map: &[u8], from: u64, end: u64, minimum: u64, want: u64) -> Option<(u64, u64)> {
    let (mut n, mut len) = (from, 0);
    while n < end {
        if len == 0 && n % 8 == 0 && map[(n / 8) as usize] == 0xFF {
            n += 8;
            continue;
        }
        if bit(map, n) {
            if len >= minimum {
                return Some((n - len, len));
            }
            len = 0;
        } else {
            len += 1;
            if len == want {
                return Some((n + 1 - len, len));
            }
        }
        n += 1;
    }
    (len >= minimum).then(|| (end - len, len))
}

fn queue_range(queue: &mut Queue, xid: u64, mut first: u64, mut len: u64) {
    if let Some((&(x, before), &n)) = queue.range(..(xid, first)).next_back() {
        if x == xid && before + n == first {
            queue.remove(&(xid, before));
            (first, len) = (before, n + len);
        }
    }
    if let Some(n) = queue.remove(&(xid, first + len)) {
        len += n;
    }
    queue.insert((xid, first), len);
}

fn read_queue<'a>(
    find: &impl Fn(u64) -> Result<&'a Vec<u8>>,
    oid: u64,
    root: bool,
    out: &mut Queue,
    depth: u32,
) -> Result<()> {
    let d = find(oid)?;
    let (level, count) = (u16_at(d, 34)?, u32_at(d, 36)? as usize);
    let toc = 56 + u16_at(d, 40)? as usize;
    let keys = toc + u16_at(d, 42)? as usize;
    let end = d.len() - if root { 40 } else { 0 };
    if u16_at(d, 32)? & 4 == 0 || count > d.len() / 4 || depth > 4 {
        return Err(Error::corrupt("bad free queue"));
    }
    for i in 0..count {
        let key = slice(d, keys + u16_at(d, toc + i * 4)? as usize, 16)?;
        let v = u16_at(d, toc + i * 4 + 2)?;
        let value = if v == NO_INDEX {
            1
        } else {
            u64_at(d, end.checked_sub(v as usize).ok_or_else(|| Error::corrupt("bad free queue"))?)?
        };
        if level == 0 {
            out.insert((u64_at(key, 0)?, u64_at(key, 8)?), value);
        } else {
            read_queue(find, value, false, out, depth + 1)?;
        }
    }
    Ok(())
}

/// Rebuilds a free queue's tree and swaps its nodes in `objects`.
fn write_queue(
    objects: &mut Vec<Ephemeral>,
    queue: &Queue,
    root: u64,
    node_limit: usize,
    block_size: usize,
    next_oid: &mut u64,
) -> Result<()> {
    const FIXED: Option<(usize, usize)> = Some((16, 8));
    const TYPE_ROOT: u32 = 0x8000_0002;
    const TYPE_NODE: u32 = 0x8000_0003;
    const SUBTYPE: u32 = 9;
    let position = objects.iter().position(|o| o.oid == root).ok_or_else(|| Error::corrupt("missing free queue"))?;
    let old = &objects[position];
    let (fs_oid, mut info) = (old.fs_oid, old.data[old.data.len() - 40..].to_vec());

    // Collect the ids of the old child nodes for reuse.
    let mut spare = Vec::new();
    let mut pending = vec![(root, true)];
    while let Some((oid, is_root)) = pending.pop() {
        let d = &objects.iter().find(|o| o.oid == oid).ok_or_else(|| Error::corrupt("missing free queue"))?.data;
        if u16_at(d, 34)? > 0 {
            let toc = 56 + u16_at(d, 40)? as usize;
            let end = d.len() - if is_root { 40 } else { 0 };
            for i in 0..u32_at(d, 36)? as usize {
                let v = u16_at(d, toc + i * 4 + 2)? as usize;
                let child = u64_at(d, end.checked_sub(v).ok_or_else(|| Error::corrupt("bad free queue"))?)?;
                spare.push(child);
                pending.push((child, false));
            }
        }
    }
    objects.retain(|o| !spare.contains(&o.oid));
    let position = objects.iter().position(|o| o.oid == root).unwrap();

    let mut entries: Vec<Record> = queue
        .iter()
        .map(|(&(xid, first), &len)| {
            let key = [xid.to_le_bytes(), first.to_le_bytes()].concat();
            (key, if len == 1 { Vec::new() } else { len.to_le_bytes().to_vec() })
        })
        .collect();
    let room = |root: bool| (block_size - 56 - if root { 40 } else { 0 }) / 28;
    let mut nodes = Vec::new();
    let mut level = 0;
    while entries.len() > room(true) {
        let mut parents = Vec::new();
        for part in entries.chunks(room(false)) {
            let oid = spare.pop().unwrap_or_else(|| {
                *next_oid += 1;
                *next_oid - 1
            });
            let mut data = encode_node(block_size, false, level, FIXED, part);
            put_u32(&mut data, 24, TYPE_NODE);
            put_u32(&mut data, 28, SUBTYPE);
            parents.push((part[0].0.clone(), oid.to_le_bytes().to_vec()));
            nodes.push(Ephemeral { oid, fs_oid, data });
        }
        entries = parents;
        level += 1;
    }
    if nodes.len() + 1 > node_limit.max(1) {
        return Err(Error::unsupported("too many scattered blocks freed at once"));
    }
    let mut data = encode_node(block_size, true, level, FIXED, &entries);
    put_u32(&mut data, 24, TYPE_ROOT);
    put_u32(&mut data, 28, SUBTYPE);
    if !queue.is_empty() {
        put_u32(&mut info, 16, 16); // longest key so far
    }
    if queue.values().any(|&len| len > 1) {
        put_u32(&mut info, 20, 8); // longest value so far
    }
    put_u64(&mut info, 24, queue.len() as u64);
    put_u64(&mut info, 32, nodes.len() as u64 + 1);
    let at = data.len() - 40;
    data[at..].copy_from_slice(&info);
    objects[position].data = data;
    objects.splice(position + 1..position + 1, nodes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs() {
        let map = [0xFF, 0b0000_1111, 0, 0b1000_0001];
        assert_eq!(find_run(&map, 0, 32, 1, 4), Some((12, 4)));
        assert_eq!(find_run(&map, 0, 32, 1, 100), Some((12, 12)));
        assert_eq!(find_run(&map, 0, 32, 13, 100), None);
        assert_eq!(find_run(&map, 24, 32, 1, 100), Some((25, 6)));
        assert_eq!(find_run(&map, 24, 30, 1, 100), Some((25, 5)));
    }

    #[test]
    fn queue_merges_neighbours() {
        let mut q = Queue::new();
        for (x, first, len) in [(1, 10, 1), (1, 12, 2), (1, 11, 1), (2, 14, 1), (1, 5, 5)] {
            queue_range(&mut q, x, first, len);
        }
        assert_eq!(q.into_iter().collect::<Vec<_>>(), [((1, 5), 9), ((2, 14), 1)]);
    }
}

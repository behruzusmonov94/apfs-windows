//! Copy-on-write editing of B-trees.
//!
//! Changed nodes are kept decoded in memory until the transaction commits;
//! nothing on disk that the previous checkpoint uses is ever overwritten.

use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap, HashSet},
    ops::ControlFlow,
};

use vfs_core::{Error, Result};

use crate::{
    btree::Visit,
    bytes::{put_u16, put_u32, put_u64, slice, u16_at, u32_at, u64_at},
    txn::Env,
};

const HEADER: usize = 56;
const INFO: usize = 40;
const ROOT: u16 = 1;
const LEAF: u16 = 2;
const FIXED_KV: u16 = 4;
/// Clean nodes kept decoded before the cache is dropped.
const MAX_CLEAN: usize = 8192;

pub type Record = (Vec<u8>, Vec<u8>);

struct Node {
    level: u16,
    entries: Vec<Record>,
    dirty: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// Nodes are named by block number, so a changed node gets a new name.
    Physical,
    /// Nodes keep their object id; the volume's object map (whose tree root is
    /// given here, as of the last commit) says where they are.
    Virtual { omap_root: u64 },
}

pub struct EditTree {
    kind: Kind,
    pub root: u64,
    subtype: u32,
    compare: fn(&[u8], &[u8]) -> Ordering,
    /// Key and value sizes if fixed.
    fixed: Option<(usize, usize)>,
    /// Whether the blocks count towards the volume's space usage.
    in_volume: bool,
    /// The root's trailing `btree_info`; counters are kept below.
    info: Vec<u8>,
    key_count: u64,
    node_count: u64,
    longest: (u32, u32),
    nodes: HashMap<u64, Node>,
    /// Nodes created by this transaction.
    fresh: HashSet<u64>,
    /// Virtual nodes that existed before and are gone now.
    removed: BTreeSet<u64>,
    /// About how many nodes the next commit has to write.
    changed: usize,
}

impl EditTree {
    pub fn open(
        env: &Env,
        kind: Kind,
        root: u64,
        subtype: u32,
        compare: fn(&[u8], &[u8]) -> Ordering,
        in_volume: bool,
    ) -> Result<Self> {
        let block = env.container.object(locate(env, kind, root)?)?;
        let flags = u16_at(&block, 32)?;
        let info = block[block.len() - INFO..].to_vec();
        if flags & ROOT == 0 || u32_at(&info, 4)? as usize != block.len() || u32_at(&block, 28)? != subtype {
            return Err(Error::unsupported("writing to this kind of B-tree"));
        }
        let sizes = (u32_at(&info, 8)? as usize, u32_at(&info, 12)? as usize);
        Ok(Self {
            kind,
            root,
            subtype,
            compare,
            fixed: (flags & FIXED_KV != 0).then_some(sizes),
            in_volume,
            key_count: u64_at(&info, 24)?,
            node_count: u64_at(&info, 32)?,
            longest: (u32_at(&info, 16)?, u32_at(&info, 20)?),
            info,
            nodes: HashMap::new(),
            fresh: HashSet::new(),
            removed: BTreeSet::new(),
            changed: 0,
        })
    }

    pub fn is_dirty(&self) -> bool {
        !self.fresh.is_empty() || !self.removed.is_empty() || self.nodes.values().any(|n| n.dirty)
    }

    pub fn changed_nodes(&self) -> usize {
        self.changed
    }

    /// Takes over the decoded nodes of the same tree from before a commit.
    pub fn adopt(&mut self, old: EditTree) {
        if old.root == self.root && !old.nodes.values().any(|n| n.dirty) {
            self.nodes = old.nodes;
        }
    }

    /// Visits entries in order, from the first that `position` does not call `Less`.
    pub fn scan(&mut self, env: &Env, position: &dyn Fn(&[u8]) -> Ordering, visit: &mut Visit<'_>) -> Result<()> {
        self.scan_from(env, self.root, position, visit).map(drop)
    }

    fn scan_from(
        &mut self,
        env: &Env,
        id: u64,
        position: &dyn Fn(&[u8]) -> Ordering,
        visit: &mut Visit<'_>,
    ) -> Result<ControlFlow<()>> {
        self.load(env, id)?;
        let node = &self.nodes[&id];
        let at = node.entries.partition_point(|(k, _)| position(k) == Ordering::Less);
        if node.level == 0 {
            for (k, v) in &node.entries[at..] {
                if visit(k, v)?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
        let level = node.level;
        let first = at.saturating_sub(1);
        let children: Vec<u64> = node.entries[first..].iter().map(|(_, v)| u64_at(v, 0)).collect::<Result<_>>()?;
        for child in children {
            self.check_child(env, level, child)?;
            if self.scan_from(env, child, position, visit)?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn load(&mut self, env: &Env, id: u64) -> Result<&mut Node> {
        if !self.nodes.contains_key(&id) {
            if self.nodes.len() > MAX_CLEAN {
                self.nodes.retain(|_, n| n.dirty);
            }
            let block = env.container.object(locate(env, self.kind, id)?)?;
            let node = self.decode(&block)?;
            self.nodes.insert(id, node);
        }
        Ok(self.nodes.get_mut(&id).unwrap())
    }

    fn decode(&self, d: &[u8]) -> Result<Node> {
        let flags = u16_at(d, 32)?;
        let (level, count) = (u16_at(d, 34)?, u32_at(d, 36)? as usize);
        let toc = HEADER + u16_at(d, 40)? as usize;
        let keys = toc + u16_at(d, 42)? as usize;
        let end = if flags & ROOT != 0 { d.len() - INFO } else { d.len() };
        if count > d.len() / 4 || (level == 0) != (flags & LEAF != 0) || self.fixed.is_some() != (flags & FIXED_KV != 0)
        {
            return Err(Error::corrupt("bad B-tree node header"));
        }
        let mut entries = Vec::with_capacity(count + 1);
        for i in 0..count {
            let (k, klen, v, vlen) = match self.fixed {
                Some((klen, vlen)) => {
                    let at = toc + i * 4;
                    (u16_at(d, at)?, klen, u16_at(d, at + 2)?, if level == 0 { vlen } else { 8 })
                }
                None => {
                    let at = toc + i * 8;
                    let len = |o| u16_at(d, at + o).map(usize::from);
                    (u16_at(d, at)?, len(2)?, u16_at(d, at + 4)?, len(6)?)
                }
            };
            let key = slice(d, keys + k as usize, klen)?.to_vec();
            let start = end.checked_sub(v as usize).ok_or_else(|| Error::corrupt("B-tree value out of range"))?;
            entries.push((key, slice(d, start, vlen)?.to_vec()));
        }
        Ok(Node { level, entries, dirty: false })
    }

    /// Levels must fall by one on the way down, which also rules out loops.
    fn check_child(&mut self, env: &Env, level: u16, child: u64) -> Result<()> {
        if self.load(env, child)?.level + 1 != level {
            return Err(Error::corrupt("bad B-tree level"));
        }
        Ok(())
    }

    /// Bytes the entries take up, and the bytes available for them.
    fn fits(&self, entries: &[Record], block_size: usize, root: bool) -> bool {
        let toc_entry = if self.fixed.is_some() { 4 } else { 8 };
        let used: usize = entries.iter().map(|(k, v)| k.len() + v.len()).sum();
        used + entries.len().next_multiple_of(8).max(8) * toc_entry <= capacity(block_size, root)
    }

    /// Position of `key`, or where it would go.
    fn search(&self, node: &Node, key: &[u8]) -> std::result::Result<usize, usize> {
        node.entries.binary_search_by(|(k, _)| (self.compare)(k, key))
    }

    /// Entries from `start` on, for as long as `want` accepts them.
    pub fn collect(
        &mut self,
        env: &Env,
        start: &[u8],
        want: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Vec<Record>> {
        let mut out = Vec::new();
        self.collect_from(env, self.root, Some(start), want, &mut out)?;
        Ok(out)
    }

    fn collect_from(
        &mut self,
        env: &Env,
        id: u64,
        start: Option<&[u8]>,
        want: &mut dyn FnMut(&[u8], &[u8]) -> bool,
        out: &mut Vec<Record>,
    ) -> Result<bool> {
        self.load(env, id)?;
        let node = &self.nodes[&id];
        let at = start.map_or(Ok(0), |s| self.search(node, s));
        if node.level == 0 {
            for (k, v) in &node.entries[at.unwrap_or_else(|i| i)..] {
                if !want(k, v) {
                    return Ok(false);
                }
                out.push((k.clone(), v.clone()));
            }
            return Ok(true);
        }
        let first = at.unwrap_or_else(|i| i.saturating_sub(1));
        let level = node.level;
        let children: Vec<u64> = node.entries[first..].iter().map(|(_, v)| u64_at(v, 0)).collect::<Result<_>>()?;
        for (i, child) in children.into_iter().enumerate() {
            self.check_child(env, level, child)?;
            if !self.collect_from(env, child, start.filter(|_| i == 0), want, out)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The last entry whose key is not greater than `key`.
    pub fn floor(&mut self, env: &Env, key: &[u8]) -> Result<Option<Record>> {
        let mut id = self.root;
        loop {
            self.load(env, id)?;
            let node = &self.nodes[&id];
            let i = match self.search(node, key) {
                Ok(i) => i,
                Err(0) => return Ok(None),
                Err(i) => i - 1,
            };
            let (k, v) = &node.entries[i];
            if node.level == 0 {
                return Ok(Some((k.clone(), v.clone())));
            }
            let (level, child) = (node.level, u64_at(v, 0)?);
            self.check_child(env, level, child)?;
            id = child;
        }
    }

    pub fn get(&mut self, env: &Env, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let compare = self.compare;
        Ok(self.floor(env, key)?.filter(|(k, _)| compare(k, key) == Ordering::Equal).map(|(_, v)| v))
    }

    /// Inserts or replaces a record.
    pub fn put(&mut self, env: &mut Env, key: &[u8], value: &[u8]) -> Result<()> {
        self.edit(env, key, Some(value))
    }

    pub fn delete(&mut self, env: &mut Env, key: &[u8]) -> Result<()> {
        self.edit(env, key, None)
    }

    fn edit(&mut self, env: &mut Env, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        env.changes += 1;
        // Walk down, remembering which child was taken at each level.
        let (mut path, mut id) = (Vec::new(), self.root);
        while self.load(env, id)?.level > 0 {
            let node = &self.nodes[&id];
            let i = self.search(node, key).unwrap_or_else(|i| i.saturating_sub(1));
            let next = u64_at(&node.entries.get(i).ok_or_else(|| Error::corrupt("empty B-tree index node"))?.1, 0)?;
            let level = node.level;
            self.check_child(env, level, next)?;
            path.push((id, i));
            id = next;
        }

        let position = self.search(&self.nodes[&id], key);
        id = self.touch(env, id)?;
        let entries = &mut self.nodes.get_mut(&id).unwrap().entries;
        let mut appended = false;
        match (position, value) {
            (Ok(i), Some(v)) => entries[i] = (key.to_vec(), v.to_vec()),
            (Ok(i), None) => {
                entries.remove(i);
                self.key_count -= 1;
            }
            (Err(i), Some(v)) => {
                appended = i == entries.len();
                entries.insert(i, (key.to_vec(), v.to_vec()));
                self.key_count += 1;
            }
            (Err(_), None) => return Err(Error::corrupt("B-tree record to delete does not exist")),
        }
        if let Some(v) = value {
            self.longest = (self.longest.0.max(key.len() as u32), self.longest.1.max(v.len() as u32));
        }

        // Walk back up, updating each parent's entry for the changed child.
        while let Some((parent, i)) = path.pop() {
            let replacement = self.settle(env, id, appended)?;
            let old = &self.load(env, parent)?.entries[i];
            if let [(k, v)] = &replacement[..] {
                if *k == old.0 && *v == old.1 {
                    // The root still changes: it holds the record count.
                    self.touch(env, self.root)?;
                    return Ok(());
                }
            }
            id = self.touch(env, parent)?;
            let entries = &mut self.nodes.get_mut(&id).unwrap().entries;
            appended = i + 1 == entries.len();
            entries.splice(i..=i, replacement);
        }
        self.settle_root(env, appended)
    }

    /// Marks a node as changed, moving it if it is physical. Returns its id.
    fn touch(&mut self, env: &mut Env, id: u64) -> Result<u64> {
        self.load(env, id)?;
        if self.kind != Kind::Physical || self.fresh.contains(&id) {
            let node = self.nodes.get_mut(&id).unwrap();
            self.changed += !std::mem::replace(&mut node.dirty, true) as usize;
            return Ok(id);
        }
        let new = self.new_id(env)?;
        let mut node = self.nodes.remove(&id).unwrap();
        node.dirty = true;
        self.nodes.insert(new, node);
        env.free_metadata(id, self.in_volume)?;
        if id == self.root {
            self.root = new;
        }
        Ok(new)
    }

    fn new_id(&mut self, env: &mut Env) -> Result<u64> {
        let id = match self.kind {
            Kind::Physical => env.alloc_metadata(self.in_volume)?,
            Kind::Virtual { .. } => env.new_oid(),
        };
        self.changed += 1;
        self.fresh.insert(id);
        Ok(id)
    }

    fn drop_node(&mut self, env: &mut Env, id: u64) -> Result<()> {
        self.nodes.remove(&id);
        self.node_count -= 1;
        let fresh = self.fresh.remove(&id);
        match self.kind {
            Kind::Physical => env.free_metadata(id, self.in_volume)?,
            Kind::Virtual { .. } if !fresh => {
                self.removed.insert(id);
            }
            Kind::Virtual { .. } => {}
        }
        Ok(())
    }

    /// Splits or removes a changed node; returns the entries its parent needs.
    fn settle(&mut self, env: &mut Env, id: u64, appended: bool) -> Result<Vec<Record>> {
        let node = &self.nodes[&id];
        if node.entries.is_empty() {
            self.drop_node(env, id)?;
            return Ok(Vec::new());
        }
        let block_size = env.block_size;
        let mut out = vec![(node.entries[0].0.clone(), id.to_le_bytes().to_vec())];
        if !self.fits(&node.entries, block_size, false) {
            let level = node.level;
            let entries = std::mem::take(&mut self.nodes.get_mut(&id).unwrap().entries);
            let mut parts = self.split(entries, block_size, appended)?.into_iter();
            self.nodes.get_mut(&id).unwrap().entries = parts.next().unwrap();
            out.extend(self.add_nodes(env, level, parts)?);
        }
        Ok(out)
    }

    fn add_nodes(
        &mut self,
        env: &mut Env,
        level: u16,
        parts: impl Iterator<Item = Vec<Record>>,
    ) -> Result<Vec<Record>> {
        parts
            .map(|entries| {
                let id = self.new_id(env)?;
                let link = (entries[0].0.clone(), id.to_le_bytes().to_vec());
                self.nodes.insert(id, Node { level, entries, dirty: true });
                self.node_count += 1;
                Ok(link)
            })
            .collect()
    }

    /// Divides entries into nodes that fit. Appending fills nodes up, because
    /// more entries usually follow; otherwise the halves are about equal.
    fn split(&self, entries: Vec<Record>, block_size: usize, appended: bool) -> Result<Vec<Vec<Record>>> {
        let total: usize = entries.iter().map(|(k, v)| k.len() + v.len() + 8).sum();
        let target = if appended { usize::MAX } else { total / 2 };
        let mut parts: Vec<Vec<Record>> = vec![Vec::new()];
        let mut size = 0;
        for entry in entries {
            let len = entry.0.len() + entry.1.len() + 8;
            let part = parts.last_mut().unwrap();
            part.push(entry);
            size += len;
            if part.len() > 1 && (size > target || !self.fits(part, block_size, false)) {
                let entry = part.pop().unwrap();
                parts.push(vec![entry]);
                size = len;
            }
        }
        if parts.iter().any(|p| !self.fits(p, block_size, false)) {
            return Err(Error::unsupported("B-tree record too large"));
        }
        Ok(parts)
    }

    fn settle_root(&mut self, env: &mut Env, appended: bool) -> Result<()> {
        let block_size = env.block_size;
        loop {
            let root = &self.nodes[&self.root];
            if root.level > 0 && root.entries.is_empty() {
                self.nodes.get_mut(&self.root).unwrap().level = 0;
            } else if root.level > 0 && root.entries.len() == 1 {
                // Pull up an only child if it fits next to the root's info.
                let child = u64_at(&root.entries[0].1, 0)?;
                let node = self.load(env, child)?;
                let (level, entries) = (node.level, node.entries.clone());
                if !self.fits(&entries, block_size, true) {
                    return Ok(());
                }
                self.drop_node(env, child)?;
                let root = self.nodes.get_mut(&self.root).unwrap();
                (root.level, root.entries) = (level, entries);
            } else if !self.fits(&root.entries, block_size, true) {
                let level = root.level;
                let entries = std::mem::take(&mut self.nodes.get_mut(&self.root).unwrap().entries);
                let parts = self.split(entries, block_size, appended)?;
                let links = self.add_nodes(env, level, parts.into_iter())?;
                let root = self.nodes.get_mut(&self.root).unwrap();
                (root.level, root.entries) = (level + 1, links);
                return Ok(());
            } else {
                return Ok(());
            }
        }
    }

    /// Writes changed nodes. For a virtual tree, `omap` learns the new locations.
    pub fn commit(&mut self, env: &mut Env, mut omap: Option<&mut EditTree>) -> Result<()> {
        for oid in std::mem::take(&mut self.removed) {
            forget_location(env, omap.as_deref_mut().unwrap(), oid, self.in_volume)?;
        }
        let mut dirty: Vec<u64> = self.nodes.iter().filter(|(_, n)| n.dirty).map(|(&id, _)| id).collect();
        dirty.sort_unstable();
        for id in dirty {
            let block = match self.kind {
                Kind::Physical => id,
                Kind::Virtual { .. } => {
                    let omap = omap.as_deref_mut().unwrap();
                    if !self.fresh.contains(&id) {
                        forget_location(env, omap, id, self.in_volume)?;
                    }
                    let block = env.alloc_metadata(self.in_volume)?;
                    omap.put(env, &omap_key(id, env.xid), &omap_value(env.block_size, block))?;
                    block
                }
            };
            let data = self.encode(env, id);
            env.write_block(block, &data)?;
            self.nodes.get_mut(&id).unwrap().dirty = false;
        }
        Ok(())
    }

    fn encode(&self, env: &Env, id: u64) -> Vec<u8> {
        let node = &self.nodes[&id];
        let root = id == self.root;
        let mut b = encode_node(env.block_size, root, node.level, self.fixed, &node.entries);
        if root {
            let at = b.len() - INFO;
            b[at..].copy_from_slice(&self.info);
            put_u32(&mut b, at + 16, self.longest.0);
            put_u32(&mut b, at + 20, self.longest.1);
            put_u64(&mut b, at + 24, self.key_count);
            put_u64(&mut b, at + 32, self.node_count);
        }
        let storage = if self.kind == Kind::Physical { 0x4000_0000 } else { 0 };
        put_u32(&mut b, 24, storage | if root { 2 } else { 3 });
        put_u32(&mut b, 28, self.subtype);
        env.seal(&mut b, id);
        b
    }
}

fn capacity(block_size: usize, root: bool) -> usize {
    block_size - HEADER - if root { INFO } else { 0 }
}

/// Lays out a node: table of contents, keys growing up, values growing down.
/// An empty value in a fixed-size node becomes a "ghost", stored as no value.
pub fn encode_node(
    block_size: usize,
    root: bool,
    level: u16,
    fixed: Option<(usize, usize)>,
    entries: &[Record],
) -> Vec<u8> {
    const NOTHING: u16 = u16::MAX;
    let mut b = vec![0; block_size];
    let toc_len = match fixed {
        // As large as a full node needs, which is what macOS reserves.
        Some((k, v)) => {
            let v = if level == 0 { v } else { 8 };
            (capacity(block_size, root) / (k + v + 4)).next_multiple_of(8) * 4
        }
        None => entries.len().next_multiple_of(8).max(8) * 8,
    };
    let keys = HEADER + toc_len;
    let end = HEADER + capacity(block_size, root);
    let (mut k, mut v) = (0, 0);
    for (i, (key, value)) in entries.iter().enumerate() {
        b[keys + k..keys + k + key.len()].copy_from_slice(key);
        v += value.len();
        b[end - v..end - v + value.len()].copy_from_slice(value);
        if fixed.is_some() {
            put_u16(&mut b, HEADER + i * 4, k as u16);
            put_u16(&mut b, HEADER + i * 4 + 2, if value.is_empty() { NOTHING } else { v as u16 });
        } else {
            let at = HEADER + i * 8;
            for (j, n) in [k, key.len(), v, value.len()].into_iter().enumerate() {
                put_u16(&mut b, at + j * 2, n as u16);
            }
        }
        k += key.len();
    }
    let flags =
        if root { ROOT } else { 0 } | if level == 0 { LEAF } else { 0 } | if fixed.is_some() { FIXED_KV } else { 0 };
    put_u16(&mut b, 32, flags);
    put_u16(&mut b, 34, level);
    put_u32(&mut b, 36, entries.len() as u32);
    // Table of contents, free space, then two empty free lists.
    for (at, n) in [0, toc_len, k, end - keys - k - v].into_iter().enumerate() {
        put_u16(&mut b, 40 + at * 2, n as u16);
    }
    put_u16(&mut b, 48, NOTHING);
    put_u16(&mut b, 52, NOTHING);
    b
}

fn locate(env: &Env, kind: Kind, id: u64) -> Result<u64> {
    match kind {
        Kind::Physical => Ok(id),
        Kind::Virtual { omap_root } => env.container.omap_lookup(omap_root, id, env.container.xid),
    }
}

pub fn omap_key(oid: u64, xid: u64) -> Vec<u8> {
    [oid.to_le_bytes(), xid.to_le_bytes()].concat()
}

pub fn omap_value(size: usize, block: u64) -> Vec<u8> {
    let mut v = vec![0; 16];
    put_u32(&mut v, 4, size as u32);
    put_u64(&mut v, 8, block);
    v
}

/// Orders object map keys: object id, then transaction.
pub fn compare_omap(a: &[u8], b: &[u8]) -> Ordering {
    let key = |k: &[u8]| (u64_at(k, 0).unwrap_or(0), u64_at(k, 8).unwrap_or(0));
    key(a).cmp(&key(b))
}

/// Removes an object's map entry and frees the block it was in.
pub fn forget_location(env: &mut Env, omap: &mut EditTree, oid: u64, in_volume: bool) -> Result<()> {
    let (key, value) = omap
        .floor(env, &omap_key(oid, u64::MAX))?
        .filter(|(k, _)| u64_at(k, 0).is_ok_and(|o| o == oid))
        .ok_or_else(|| Error::corrupt("object is not in the object map"))?;
    if u32_at(&value, 0)? != 0 {
        return Err(Error::unsupported("changing an object with special flags"));
    }
    omap.delete(env, &key)?;
    env.free_metadata(u64_at(&value, 8)?, in_volume)
}

use std::{cmp::Ordering, ops::ControlFlow, sync::Arc};

use vfs_core::{Error, Result};

use crate::{
    bytes::{slice, u16_at, u32_at, u64_at},
    container::Container,
};

const HEADER: usize = 56;
const INFO: usize = 40;
const ROOT: u16 = 1;
const LEAF: u16 = 2;
const FIXED_KV: u16 = 4;

struct Node {
    data: Arc<[u8]>,
    flags: u16,
    level: u16,
    count: usize,
    toc: usize,
    keys: usize,
    /// Value offsets count backwards from here.
    vals_end: usize,
    /// Key and value lengths for fixed-size entries.
    fixed: (usize, usize),
}

impl Node {
    fn parse(data: Arc<[u8]>, fixed: (usize, usize)) -> Result<Self> {
        let flags = u16_at(&data, 32)?;
        let toc = HEADER + u16_at(&data, 40)? as usize;
        let vals_end = if flags & ROOT != 0 { data.len() - INFO } else { data.len() };
        let node = Node {
            flags,
            level: u16_at(&data, 34)?,
            count: u32_at(&data, 36)? as usize,
            toc,
            keys: toc + u16_at(&data, 42)? as usize,
            vals_end,
            fixed,
            data,
        };
        if node.count > node.data.len() / 4 || node.is_leaf() != (node.level == 0) {
            return Err(Error::corrupt("bad B-tree node header"));
        }
        Ok(node)
    }

    fn is_leaf(&self) -> bool {
        self.flags & LEAF != 0
    }

    fn key(&self, i: usize) -> Result<&[u8]> {
        let d = &self.data;
        let (off, len) = if self.flags & FIXED_KV != 0 {
            (u16_at(d, self.toc + i * 4)?, self.fixed.0)
        } else {
            let e = self.toc + i * 8;
            (u16_at(d, e)?, u16_at(d, e + 2)? as usize)
        };
        slice(d, self.keys + off as usize, len)
    }

    fn value(&self, i: usize) -> Result<&[u8]> {
        let d = &self.data;
        let (off, len) = if self.flags & FIXED_KV != 0 {
            let len = if self.is_leaf() { self.fixed.1 } else { 8 };
            (u16_at(d, self.toc + i * 4 + 2)?, len)
        } else {
            let e = self.toc + i * 8 + 4;
            (u16_at(d, e)?, u16_at(d, e + 2)? as usize)
        };
        if off == u16::MAX {
            return Ok(&[]); // a key without a value
        }
        let start =
            self.vals_end.checked_sub(off as usize).ok_or_else(|| Error::corrupt("B-tree value out of range"))?;
        slice(d, start, len)
    }

    /// Number of leading keys for which `pred` holds.
    fn partition(&self, mut pred: impl FnMut(&[u8]) -> bool) -> Result<usize> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if pred(self.key(mid)?) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
}

/// Maps the object ids stored in index nodes to block numbers.
#[derive(Clone, Copy)]
pub enum Resolver {
    /// Ids are block numbers.
    Physical,
    /// Ids go through the object map whose tree root is at this block.
    Omap { root: u64, xid: u64 },
}

#[derive(Clone, Copy)]
pub struct Tree<'a> {
    container: &'a Container,
    root: u64,
    resolver: Resolver,
}

pub type Visit<'v> = dyn FnMut(&[u8], &[u8]) -> Result<ControlFlow<()>> + 'v;
/// Orders an on-disk key relative to the search target.
type Compare<'c> = dyn Fn(&[u8]) -> Ordering + 'c;

impl<'a> Tree<'a> {
    /// `root` is an object id that `resolver` understands.
    pub fn new(container: &'a Container, root: u64, resolver: Resolver) -> Self {
        Self { container, root, resolver }
    }

    fn node(&self, oid: u64, fixed: (usize, usize)) -> Result<Node> {
        let block = match self.resolver {
            Resolver::Physical => oid,
            Resolver::Omap { root, xid } => self.container.omap_lookup(root, oid, xid)?,
        };
        Node::parse(self.container.object(block)?, fixed)
    }

    fn root_node(&self) -> Result<Node> {
        let mut node = self.node(self.root, (0, 0))?;
        if node.flags & ROOT == 0 {
            return Err(Error::corrupt("B-tree root is not a root node"));
        }
        let info = node.data.len() - INFO;
        node.fixed = (u32_at(&node.data, info + 8)? as usize, u32_at(&node.data, info + 12)? as usize);
        Ok(node)
    }

    fn child(&self, parent: &Node, i: usize) -> Result<Node> {
        let node = self.node(u64_at(parent.value(i)?, 0)?, parent.fixed)?;
        // Levels must decrease, which also rules out cycles.
        if node.level + 1 != parent.level || node.flags & ROOT != 0 {
            return Err(Error::corrupt("bad B-tree level"));
        }
        Ok(node)
    }

    /// Finds the last entry whose key is not greater than the target.
    pub fn floor<T>(&self, cmp: &Compare<'_>, found: impl FnOnce(&[u8], &[u8]) -> Result<T>) -> Result<Option<T>> {
        let mut node = self.root_node()?;
        loop {
            let n = node.partition(|k| cmp(k) != Ordering::Greater)?;
            if n == 0 {
                return Ok(None);
            }
            if node.is_leaf() {
                return found(node.key(n - 1)?, node.value(n - 1)?).map(Some);
            }
            node = self.child(&node, n - 1)?;
        }
    }

    /// Visits entries in order, starting at the first key not less than the target.
    pub fn scan(&self, cmp: &Compare<'_>, visit: &mut Visit<'_>) -> Result<()> {
        self.scan_node(&self.root_node()?, Some(cmp), visit).map(|_| ())
    }

    fn scan_node(&self, node: &Node, cmp: Option<&Compare<'_>>, visit: &mut Visit<'_>) -> Result<ControlFlow<()>> {
        let before = match cmp {
            Some(cmp) => node.partition(|k| cmp(k) == Ordering::Less)?,
            None => 0,
        };
        if node.is_leaf() {
            for i in before..node.count {
                if visit(node.key(i)?, node.value(i)?)?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
        } else {
            // The child before the first greater-or-equal key may still hold matches.
            let first = before.saturating_sub(1);
            for i in first..node.count {
                let bound = if i == first { cmp } else { None };
                if self.scan_node(&self.child(node, i)?, bound, visit)?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

use std::sync::Arc;

use vfs_core::{Error, FileHandle, Result};

use crate::container::Container;

pub(crate) struct Extent {
    pub logical: u64,
    pub len: u64,
    /// Byte offset in the container, or `None` for a hole.
    pub physical: Option<u64>,
}

/// A data stream: file contents or a large extended attribute.
pub(crate) struct Stream {
    container: Arc<Container>,
    /// Sorted, non-overlapping; physically adjacent extents are merged.
    extents: Vec<Extent>,
    size: u64,
}

impl Stream {
    pub fn new(container: Arc<Container>, size: u64) -> Self {
        Self { container, extents: Vec::new(), size }
    }

    pub fn push(&mut self, e: Extent) -> Result<()> {
        if e.logical.checked_add(e.len).is_none() || e.physical.is_some_and(|p| p.checked_add(e.len).is_none()) {
            return Err(Error::corrupt("file extent out of range"));
        }
        if let Some(last) = self.extents.last_mut() {
            let end = last.logical + last.len;
            if e.logical < end {
                return Err(Error::corrupt("overlapping file extents"));
            }
            if e.logical == end && last.physical.map(|p| p + last.len) == e.physical {
                last.len += e.len;
                return Ok(());
            }
        }
        self.extents.push(e);
        Ok(())
    }

    /// Reads everything; `limit` guards against absurd sizes on damaged disks.
    pub fn read_all(&self, limit: u64) -> Result<Vec<u8>> {
        if self.size > limit {
            return Err(Error::corrupt("stream too large"));
        }
        let mut buf = vec![0; self.size as usize];
        self.read_at(&mut buf, 0)?;
        Ok(buf)
    }
}

impl FileHandle for Stream {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let total = (buf.len() as u64).min(self.size.saturating_sub(offset)) as usize;
        let mut done = 0;
        let mut i = self.extents.partition_point(|e| e.logical + e.len <= offset);
        while done < total {
            let pos = offset + done as u64;
            let rest = &mut buf[done..total];
            let max = rest.len() as u64;
            let n = match self.extents.get(i) {
                Some(e) if e.logical <= pos => {
                    let skip = pos - e.logical;
                    let n = max.min(e.len - skip) as usize;
                    match e.physical {
                        Some(p) => self.container.read_data(&mut rest[..n], p + skip)?,
                        None => rest[..n].fill(0),
                    }
                    i += 1;
                    n
                }
                // Ranges no extent covers read as zeros.
                next => {
                    let n = next.map_or(max, |e| max.min(e.logical - pos)) as usize;
                    rest[..n].fill(0);
                    n
                }
            };
            done += n;
        }
        Ok(total)
    }
}

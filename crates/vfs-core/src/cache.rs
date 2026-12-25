use std::sync::Arc;

use quick_cache::sync::Cache;

use crate::{BlockDevice, Result};

/// Concurrent cache of whole metadata blocks, keyed by block number.
///
/// File contents bypass it: they are read straight into the caller's buffer.
pub struct BlockCache {
    blocks: Cache<u64, Arc<[u8]>>,
    block_size: usize,
}

impl BlockCache {
    pub fn new(block_size: usize, capacity_bytes: usize) -> Self {
        Self { blocks: Cache::new((capacity_bytes / block_size).max(64)), block_size }
    }

    /// Returns block `number`. `validate` runs once, when the block is loaded.
    pub fn get(
        &self,
        dev: &dyn BlockDevice,
        number: u64,
        validate: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<Arc<[u8]>> {
        self.blocks.get_or_insert_with(&number, || {
            let mut buf = vec![0; self.block_size];
            let offset = number
                .checked_mul(self.block_size as u64)
                .ok_or_else(|| crate::Error::corrupt("block number out of range"))?;
            dev.read_at(&mut buf, offset)?;
            validate(&buf)?;
            Ok(buf.into())
        })
    }
}

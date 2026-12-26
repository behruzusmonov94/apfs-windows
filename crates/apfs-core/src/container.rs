use std::sync::Arc;

use vfs_core::{read_partitions, BlockCache, BlockDevice, Error, Result, Slice};

use crate::{
    btree::{Resolver, Tree},
    bytes::{slice, text, u16_at, u32_at, u64_at},
    volume::{Source, Volume},
};

/// 7C3457EF-0000-11AA-AA11-00306543ECAC in on-disk byte order.
pub const APFS_PARTITION_GUID: [u8; 16] =
    [0xEF, 0x57, 0x34, 0x7C, 0x00, 0x00, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC];

const CACHE_BYTES: usize = 64 << 20;
const MAX_VOLUMES: usize = 100;

const NX_INCOMPAT_VERSION2: u64 = 0x2;
const NX_INCOMPAT_FUSION: u64 = 0x100;

pub(crate) const INCOMPAT_CASE_INSENSITIVE: u64 = 0x1;
pub(crate) const INCOMPAT_NORMALIZATION_INSENSITIVE: u64 = 0x8;
const INCOMPAT_SEALED: u64 = 0x20;
const FS_UNENCRYPTED: u64 = 0x1;

/// Finds APFS containers on a disk: each APFS partition, or the whole device.
pub fn find_containers(dev: Arc<dyn BlockDevice>) -> Result<Vec<Container>> {
    let mut magic = [0; 4];
    if dev.size() >= 4096 {
        dev.read_at(&mut magic, 32)?;
    }
    if &magic == b"NXSB" {
        return Ok(vec![Container::open(dev)?]);
    }
    read_partitions(&*dev)?
        .into_iter()
        .filter(|p| p.type_guid == APFS_PARTITION_GUID)
        .map(|p| Container::open(Arc::new(Slice::new(dev.clone(), p.start, p.len)?)))
        .collect()
}

/// None, system, user, data and backup; not recovery, preboot, swap and others.
const SHOWN_ROLES: [u16; 5] = [0, 1, 2, 1 << 6, 6 << 6];

pub struct Container {
    pub(crate) dev: Arc<dyn BlockDevice>,
    cache: BlockCache,
    block_size: u32,
    block_count: u64,
    pub(crate) xid: u64,
    pub(crate) omap_root: u64,
    pub(crate) volume_oids: Vec<u64>,
    /// The newest superblock, as read from disk.
    pub(crate) superblock: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub index: usize,
    pub name: String,
    pub encrypted: bool,
    pub sealed: bool,
    pub case_sensitive: bool,
    /// Stays the same when the volume is renamed or changed.
    pub uuid: [u8; 16],
    /// Whether this is a helper volume that macOS hides from the user.
    pub hidden: bool,
    pub files: u64,
    pub directories: u64,
    pub used_bytes: u64,
    pub(crate) incompat: u64,
    pub(crate) omap_oid: u64,
    pub(crate) root_tree_oid: u64,
}

impl Container {
    pub fn open(dev: Arc<dyn BlockDevice>) -> Result<Self> {
        let mut first = vec![0; 4096];
        dev.read_at(&mut first, 0)?;
        if &first[32..36] != b"NXSB" {
            return Err(Error::corrupt("no APFS container found"));
        }
        let block_size = u32_at(&first, 36)?;
        if !block_size.is_power_of_two() || !(4096..=65536).contains(&block_size) {
            return Err(Error::corrupt("invalid block size"));
        }
        let sb = newest_superblock(&*dev, &first, block_size as usize)?;

        let incompat = u64_at(&sb, 64)?;
        if incompat & NX_INCOMPAT_FUSION != 0 {
            return Err(Error::unsupported("Fusion Drive containers"));
        }
        if incompat & NX_INCOMPAT_VERSION2 == 0 {
            return Err(Error::unsupported("pre-release APFS version 1"));
        }
        let volumes = (u32_at(&sb, 180)? as usize).min(MAX_VOLUMES);
        let mut container = Container {
            cache: BlockCache::new(block_size as usize, CACHE_BYTES),
            dev,
            block_size,
            block_count: u64_at(&sb, 40)?,
            xid: u64_at(&sb, 16)?,
            omap_root: 0,
            superblock: Vec::new(),
            volume_oids: (0..volumes)
                .map(|i| u64_at(&sb, 184 + i * 8))
                .filter(|oid| !matches!(oid, Ok(0)))
                .collect::<Result<_>>()?,
        };
        container.omap_root = container.omap_tree(u64_at(&sb, 160)?)?;
        container.superblock = sb;
        Ok(container)
    }

    /// Number of the last change to the container, by any driver.
    pub fn transaction(&self) -> u64 {
        self.xid
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn size(&self) -> u64 {
        self.block_count.saturating_mul(self.block_size as u64)
    }

    pub fn volumes(&self) -> Result<Vec<VolumeInfo>> {
        (0..self.volume_oids.len()).map(|i| self.volume_info(i)).collect()
    }

    pub(crate) fn block_count(&self) -> u64 {
        self.block_count
    }

    pub(crate) fn volume_info(&self, index: usize) -> Result<VolumeInfo> {
        let oid = *self.volume_oids.get(index).ok_or(Error::NotFound)?;
        let sb = self.object(self.omap_lookup(self.omap_root, oid, self.xid)?)?;
        if slice(&sb, 32, 4)? != b"APSB" {
            return Err(Error::corrupt("bad volume superblock"));
        }
        let incompat = u64_at(&sb, 56)?;
        Ok(VolumeInfo {
            index,
            name: text(slice(&sb, 704, 256)?)?,
            encrypted: u64_at(&sb, 264)? & FS_UNENCRYPTED == 0,
            sealed: incompat & INCOMPAT_SEALED != 0,
            case_sensitive: incompat & INCOMPAT_CASE_INSENSITIVE == 0,
            uuid: slice(&sb, 240, 16)?.try_into().unwrap(),
            hidden: !SHOWN_ROLES.contains(&u16_at(&sb, 964)?),
            files: u64_at(&sb, 184)?,
            directories: u64_at(&sb, 192)?,
            used_bytes: u64_at(&sb, 88)?.saturating_mul(self.block_size as u64),
            incompat,
            omap_oid: u64_at(&sb, 128)?,
            root_tree_oid: u64_at(&sb, 136)?,
        })
    }

    pub fn open_volume(self: &Arc<Self>, index: usize) -> Result<Volume> {
        let info = self.volume_info(index)?;
        if info.encrypted {
            return Err(Error::unsupported("encrypted (FileVault) volumes"));
        }
        if info.sealed {
            return Err(Error::unsupported("sealed system volumes"));
        }
        let omap_root = self.omap_tree(info.omap_oid)?;
        Ok(Volume::new(self.clone(), info, Source::Disk(Resolver::Omap { root: omap_root, xid: self.xid })))
    }

    /// Reads file data directly, bypassing the metadata cache.
    pub(crate) fn read_data(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        self.dev.read_at(buf, offset)
    }

    /// Reads a metadata block and verifies its checksum.
    pub(crate) fn object(&self, block: u64) -> Result<Arc<[u8]>> {
        if block == 0 || block >= self.block_count {
            return Err(Error::corrupt("block number out of range"));
        }
        self.cache.get(&*self.dev, block, |b| {
            if checksum_ok(b) {
                Ok(())
            } else {
                Err(Error::corrupt(format!("bad checksum in block {block}")))
            }
        })
    }

    /// Block of the tree root belonging to the object map at block `omap`.
    pub(crate) fn omap_tree(&self, omap: u64) -> Result<u64> {
        u64_at(&self.object(omap)?, 48)
    }

    /// Newest location of virtual object `oid` as of transaction `xid`.
    pub(crate) fn omap_lookup(&self, root: u64, oid: u64, xid: u64) -> Result<u64> {
        const DELETED: u32 = 1;
        let target = (oid, xid);
        let missing = || Error::corrupt(format!("object {oid:#x} is not in the object map"));
        Tree::new(self, root, Resolver::Physical)
            .floor(&|k| (u64_at(k, 0).unwrap_or(0), u64_at(k, 8).unwrap_or(0)).cmp(&target), |k, v| {
                if u64_at(k, 0)? != oid || u32_at(v, 0)? & DELETED != 0 {
                    return Err(missing());
                }
                u64_at(v, 8)
            })?
            .ok_or_else(missing)
    }
}

/// Block 0 may be stale, so pick the newest valid copy in the checkpoint area.
fn newest_superblock(dev: &dyn BlockDevice, first: &[u8], block_size: usize) -> Result<Vec<u8>> {
    const MAX_CHECKPOINT_BYTES: usize = 256 << 20;
    let blocks = u32_at(first, 104)?;
    if blocks & 0x8000_0000 != 0 {
        return Err(Error::unsupported("fragmented checkpoint area"));
    }
    let len = (blocks as usize)
        .checked_mul(block_size)
        .filter(|&l| l <= MAX_CHECKPOINT_BYTES)
        .ok_or_else(|| Error::corrupt("checkpoint area too large"))?;
    let base = u64_at(first, 112)?
        .checked_mul(block_size as u64)
        .ok_or_else(|| Error::corrupt("checkpoint area out of range"))?;
    let mut area = vec![0; len];
    dev.read_at(&mut area, base)?;
    area.chunks_exact(block_size)
        .filter(|b| &b[32..36] == b"NXSB" && checksum_ok(b))
        .filter(|b| u32_at(b, 36).is_ok_and(|s| s as usize == block_size))
        .max_by_key(|b| u64_at(b, 16).unwrap_or(0))
        .map(<[u8]>::to_vec)
        .ok_or_else(|| Error::corrupt("no valid checkpoint found"))
}

/// Fletcher-64 over everything after the stored checksum. Public for tests only.
#[doc(hidden)]
pub fn fletcher64(data: &[u8]) -> u64 {
    const M: u64 = 0xFFFF_FFFF;
    let (mut a, mut b) = (0u64, 0u64);
    // 1024 words cannot overflow the sums, so reduce only once per chunk.
    for chunk in data.chunks(4096) {
        for w in chunk.as_chunks::<4>().0 {
            a += u32::from_le_bytes(*w) as u64;
            b += a;
        }
        a %= M;
        b %= M;
    }
    let lo = M - (a + b) % M;
    let hi = M - (a + lo) % M;
    hi << 32 | lo
}

pub(crate) fn checksum_ok(block: &[u8]) -> bool {
    let stored = u64::from_le_bytes(block[..8].try_into().unwrap());
    stored != 0 && stored == fletcher64(&block[8..])
}

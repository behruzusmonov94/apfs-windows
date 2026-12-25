use crate::{BlockDevice, Result};

#[derive(Debug, Clone)]
pub struct Partition {
    /// Type GUID in on-disk byte order.
    pub type_guid: [u8; 16],
    pub name: String,
    /// Byte offset and length within the disk.
    pub start: u64,
    pub len: u64,
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Reads the GUID partition table. Returns an empty list if there is none.
pub fn read_partitions(dev: &dyn BlockDevice) -> Result<Vec<Partition>> {
    for sector in [512u64, 4096] {
        if dev.size() < sector * 3 {
            break;
        }
        let mut header = [0; 92];
        dev.read_at(&mut header, sector)?;
        if &header[..8] != b"EFI PART" {
            continue;
        }
        let count = u32_at(&header, 80).min(1024) as usize;
        let entry_size = u32_at(&header, 84) as usize;
        if !(128..=4096).contains(&entry_size) {
            continue;
        }
        let Some(table) = u64_at(&header, 72).checked_mul(sector) else { continue };
        let mut entries = vec![0; count * entry_size];
        dev.read_at(&mut entries, table)?;
        return Ok(entries.chunks_exact(entry_size).filter_map(|e| parse(e, sector)).collect());
    }
    Ok(Vec::new())
}

fn parse(e: &[u8], sector: u64) -> Option<Partition> {
    let type_guid: [u8; 16] = e[..16].try_into().unwrap();
    if type_guid == [0; 16] {
        return None;
    }
    let (first, last) = (u64_at(e, 32), u64_at(e, 40));
    let sectors = last.checked_sub(first)?.checked_add(1)?;
    let name: Vec<u16> =
        e[56..128].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&c| c != 0).collect();
    Some(Partition {
        type_guid,
        name: String::from_utf16_lossy(&name),
        start: first.checked_mul(sector)?,
        len: sectors.checked_mul(sector)?,
    })
}

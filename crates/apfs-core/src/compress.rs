//! Transparent file compression ("decmpfs").

use std::{
    io::Read,
    sync::{Arc, Mutex},
};

use vfs_core::{Error, FileHandle, Result};

use crate::bytes::{slice, u32_at, u64_at};

const CHUNK: u64 = 64 << 10;
const HEADER: usize = 16;

#[derive(Clone, Copy, PartialEq)]
enum Codec {
    Raw,
    Zlib,
    Lzvn,
    Lzfse,
}

/// Parsed `com.apple.decmpfs` attribute.
pub(crate) struct Header {
    codec: Codec,
    in_resource_fork: bool,
    size: u64,
}

/// Uncompressed size, available even if the compression type is not supported.
pub(crate) fn logical_size(attr: &[u8]) -> Result<u64> {
    u64_at(attr, 8)
}

impl Header {
    pub fn parse(attr: &[u8]) -> Result<Self> {
        if slice(attr, 0, 4)? != b"fpmc" {
            return Err(Error::corrupt("bad compression header"));
        }
        let (codec, in_resource_fork) = match u32_at(attr, 4)? {
            1 | 9 => (Codec::Raw, false),
            3 => (Codec::Zlib, false),
            4 => (Codec::Zlib, true),
            7 => (Codec::Lzvn, false),
            8 => (Codec::Lzvn, true),
            10 => (Codec::Raw, true),
            11 => (Codec::Lzfse, false),
            12 => (Codec::Lzfse, true),
            t => return Err(Error::unsupported(format!("file compression type {t}"))),
        };
        Ok(Self { codec, in_resource_fork, size: u64_at(attr, 8)? })
    }

    pub fn open(
        self,
        attr: &[u8],
        resource_fork: impl FnOnce() -> Result<Box<dyn FileHandle>>,
    ) -> Result<Box<dyn FileHandle>> {
        if !self.in_resource_fork {
            let mut data = decode(self.codec, &attr[HEADER..], self.size)?;
            data.truncate(self.size as usize);
            return Ok(Box::new(Inline(data)));
        }
        let fork = resource_fork()?;
        let chunks = self.size.div_ceil(CHUNK);
        // Every chunk needs a table entry, so this also bounds the allocation.
        if chunks.saturating_mul(4) > fork.size() {
            return Err(Error::corrupt("compressed file is larger than its data allows"));
        }
        let table = if self.codec == Codec::Zlib {
            zlib_table(&*fork, chunks as usize)?
        } else {
            offset_table(&*fork, chunks as usize)?
        };
        Ok(Box::new(Chunked { fork, table, codec: self.codec, size: self.size, last: Mutex::new(None) }))
    }
}

/// Classic resource fork: big-endian header, then (offset, size) pairs.
fn zlib_table(fork: &dyn FileHandle, chunks: usize) -> Result<Vec<(u64, u32)>> {
    let mut word = [0; 4];
    read_exact(fork, &mut word, 0)?;
    let base = u32::from_be_bytes(word) as u64 + 4;
    read_exact(fork, &mut word, base)?;
    if (u32::from_le_bytes(word) as usize) < chunks {
        return Err(Error::corrupt("compression table too short"));
    }
    let mut raw = vec![0; chunks * 8];
    read_exact(fork, &mut raw, base + 4)?;
    raw.as_chunks::<8>().0.iter().map(|e| Ok((base + u32_at(e, 0)? as u64, u32_at(e, 4)?))).collect()
}

/// `chunks + 1` offsets; each chunk ends where the next one starts.
fn offset_table(fork: &dyn FileHandle, chunks: usize) -> Result<Vec<(u64, u32)>> {
    let mut raw = vec![0; (chunks + 1) * 4];
    read_exact(fork, &mut raw, 0)?;
    (0..chunks)
        .map(|i| {
            let (start, end) = (u32_at(&raw, i * 4)?, u32_at(&raw, i * 4 + 4)?);
            let len = end.checked_sub(start).ok_or_else(|| Error::corrupt("bad compression table"))?;
            Ok((start as u64, len))
        })
        .collect()
}

fn read_exact(s: &dyn FileHandle, buf: &mut [u8], offset: u64) -> Result<()> {
    if s.read_at(buf, offset)? == buf.len() {
        Ok(())
    } else {
        Err(Error::corrupt("compressed data is truncated"))
    }
}

/// Contents small enough to be stored next to the file's metadata.
pub(crate) struct Inline(pub Vec<u8>);

impl FileHandle for Inline {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let rest = self.0.get(offset.min(self.size()) as usize..).unwrap_or(&[]);
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

struct Chunked {
    fork: Box<dyn FileHandle>,
    table: Vec<(u64, u32)>,
    codec: Codec,
    size: u64,
    /// Most recent chunk, so small sequential reads do not decompress it again.
    last: Mutex<Option<(usize, Arc<Vec<u8>>)>>,
}

impl Chunked {
    fn chunk(&self, i: usize) -> Result<Arc<Vec<u8>>> {
        if let Some((n, data)) = &*self.last.lock().unwrap() {
            if *n == i {
                return Ok(data.clone());
            }
        }
        let (offset, len) = self.table[i];
        if len as u64 > CHUNK * 2 {
            return Err(Error::corrupt("compressed chunk too large"));
        }
        let mut raw = vec![0; len as usize];
        read_exact(&*self.fork, &mut raw, offset)?;
        let expected = CHUNK.min(self.size - i as u64 * CHUNK);
        let data = Arc::new(decode(self.codec, &raw, expected)?);
        *self.last.lock().unwrap() = Some((i, data.clone()));
        Ok(data)
    }
}

impl FileHandle for Chunked {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let total = (buf.len() as u64).min(self.size.saturating_sub(offset)) as usize;
        let mut done = 0;
        while done < total {
            let pos = offset + done as u64;
            let data = self.chunk((pos / CHUNK) as usize)?;
            let rest = &data[(pos % CHUNK) as usize..];
            let n = rest.len().min(total - done);
            buf[done..done + n].copy_from_slice(&rest[..n]);
            done += n;
        }
        Ok(total)
    }
}

/// Decodes to at least `expected` bytes or fails.
fn decode(codec: Codec, src: &[u8], expected: u64) -> Result<Vec<u8>> {
    let bad = || Error::corrupt("compressed data is damaged");
    if expected > 16 << 20 {
        return Err(bad());
    }
    let expected = expected as usize;
    let stored = match (codec, src.first()) {
        (_, None) => Some(src),
        (Codec::Raw, _) => Some(src),
        (Codec::Zlib, Some(b)) if b & 0x0F == 0x0F => Some(&src[1..]),
        (Codec::Lzvn, Some(0x06)) => Some(&src[1..]),
        (Codec::Lzfse, Some(0xFF)) => Some(&src[1..]),
        _ => None,
    };
    let out = match (stored, codec) {
        (Some(s), _) => s.to_vec(),
        (None, Codec::Zlib) => {
            let mut out = Vec::with_capacity(expected);
            flate2::read::ZlibDecoder::new(src).take(expected as u64).read_to_end(&mut out).map_err(|_| bad())?;
            out
        }
        (None, Codec::Lzvn) => {
            // Wrap the bare LZVN payload in the LZFSE framing the decoder expects.
            let mut framed = Vec::with_capacity(src.len() + 16);
            framed.extend_from_slice(b"bvxn");
            framed.extend_from_slice(&(expected as u32).to_le_bytes());
            framed.extend_from_slice(&(src.len() as u32).to_le_bytes());
            framed.extend_from_slice(src);
            framed.extend_from_slice(b"bvx$");
            lzfse(&framed, expected)?
        }
        (None, _) => lzfse(src, expected)?,
    };
    if out.len() < expected {
        return Err(bad());
    }
    Ok(out)
}

fn lzfse(src: &[u8], expected: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(expected);
    lzfse_rust::decode_bytes(src, &mut out).map_err(|e| Error::corrupt(format!("compressed data is damaged: {e}")))?;
    Ok(out)
}

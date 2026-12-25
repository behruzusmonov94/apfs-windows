//! Compares this driver with what macOS itself reads from the same image.
//! The image is generated on first use and kept in the target directory.
#![cfg(target_os = "macos")]

mod common;

use std::{
    collections::{HashMap, HashSet},
    fs,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use common::image;

use apfs_core::{find_containers, fletcher64, Volume};
use sha2::{Digest, Sha256};
use vfs_core::{BlockDevice, Error, FileDevice, FileKind, FileSystem, Result};

fn open(dev: Arc<dyn BlockDevice>) -> Result<Volume> {
    let container = find_containers(dev)?.pop().ok_or(Error::NotFound)?;
    Arc::new(container).open_volume(0)
}

fn volume(case_sensitive: bool) -> Volume {
    open(Arc::new(FileDevice::open(image(case_sensitive).join("test.dmg")).unwrap())).unwrap()
}

fn hash_file(vol: &Volume, id: u64) -> String {
    let file = vol.open(id).unwrap();
    assert_eq!(file.size(), vol.metadata(id).unwrap().size);
    let mut buf = vec![0; 1_000_003]; // odd size, to cross extent and chunk borders
    let (mut hash, mut pos) = (Sha256::new(), 0);
    loop {
        let n = file.read_at(&mut buf, pos).unwrap();
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        pos += n as u64;
    }
    assert_eq!(pos, file.size());
    format!("{:x}", hash.finalize())
}

fn walk(vol: &Volume, dir: u64, prefix: &str, out: &mut HashMap<String, u64>) {
    for e in vol.read_dir(dir).unwrap() {
        if prefix == "." && [".fseventsd", ".Spotlight-V100", ".Trashes"].contains(&&*e.name) {
            continue;
        }
        let path = format!("{prefix}/{}", e.name);
        match e.kind {
            FileKind::Directory => walk(vol, e.id, &path, out),
            FileKind::File => {
                out.insert(path, e.id);
            }
            _ => {}
        }
    }
}

fn matches_macos(case_sensitive: bool) {
    let manifest = fs::read_to_string(image(case_sensitive).join("manifest.txt")).unwrap();
    let vol = volume(case_sensitive);
    assert_eq!(vol.info().case_sensitive, case_sensitive);
    let mut found = HashMap::new();
    walk(&vol, vol.root(), ".", &mut found);
    let expected: HashMap<String, &str> = manifest
        .lines()
        .map(|l| l.split_once("  ").unwrap())
        // shasum marks names containing a backslash this way.
        .map(|(hash, path)| match hash.strip_prefix('\\') {
            Some(hash) => (path.replace("\\\\", "\\"), hash),
            None => (path.to_owned(), hash),
        })
        .collect();
    assert!(expected.len() > 3000);
    let names: HashSet<&str> = found.keys().map(|s| &**s).collect();
    assert_eq!(names, expected.keys().map(|s| &**s).collect());
    for (path, id) in &found {
        assert_eq!(vol.resolve(path).unwrap(), *id, "lookup of {path}");
        assert_eq!(hash_file(&vol, *id), expected[&**path], "contents of {path}");
    }
}

#[test]
fn matches_macos_case_insensitive() {
    matches_macos(false);
}

#[test]
fn matches_macos_case_sensitive() {
    matches_macos(true);
}

#[test]
fn name_rules_and_links() {
    let ci = volume(false);
    let hello = ci.resolve("/hello.txt").unwrap();
    assert_eq!(ci.resolve("/HELLO.TXT").unwrap(), hello);
    assert_eq!(ci.resolve("/hard.txt").unwrap(), hello);
    assert_eq!(ci.metadata(hello).unwrap().links, 2);
    // Precomposed and decomposed spellings name the same file.
    assert_eq!(ci.resolve("/Caf\u{e9}.txt").unwrap(), ci.resolve("/CAFE\u{301}.txt").unwrap());
    assert_eq!(ci.read_link(ci.resolve("/link").unwrap()).unwrap(), "docs/deep");
    assert!(matches!(ci.resolve("/missing"), Err(Error::NotFound)));
    assert!(matches!(ci.resolve("/hello.txt/x"), Err(Error::NotADirectory)));
    assert!(matches!(ci.open(ci.root()), Err(Error::NotAFile)));

    let cs = volume(true);
    assert!(matches!(cs.resolve("/HELLO.TXT"), Err(Error::NotFound)));
    assert_eq!(cs.resolve("/Caf\u{e9}.txt").unwrap(), cs.resolve("/Cafe\u{301}.txt").unwrap());
}

/// A device with some blocks replaced, recording which blocks get read.
struct Patched {
    base: Arc<FileDevice>,
    patches: HashMap<u64, Vec<u8>>,
    seen: Mutex<HashSet<u64>>,
}

impl BlockDevice for Patched {
    fn size(&self) -> u64 {
        self.base.size()
    }
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        if buf.len() == 4096 {
            self.seen.lock().unwrap().insert(offset);
            if let Some(p) = self.patches.get(&offset) {
                buf.copy_from_slice(p);
                return Ok(());
            }
        }
        self.base.read_at(buf, offset)
    }
}

/// Reads everything reachable, ignoring errors; only a panic or hang is a failure.
fn exercise(dev: Arc<dyn BlockDevice>) {
    let Ok(vol) = open(dev) else { return };
    let (mut pending, mut seen) = (vec![vol.root()], HashSet::new());
    let mut buf = vec![0; 100_000];
    while let Some(dir) = pending.pop() {
        if !seen.insert(dir) || seen.len() > 50 {
            continue;
        }
        for (i, e) in vol.read_dir(dir).unwrap_or_default().into_iter().enumerate() {
            if e.kind == FileKind::Directory {
                pending.push(e.id);
            } else if i % 50 == 0 || dir != vol.root() && i < 40 {
                let _ = vol.lookup(dir, &e.name);
                let _ = vol.metadata(e.id);
                let _ = vol.read_link(e.id);
                if let Ok(f) = vol.open(e.id) {
                    let _ = f.read_at(&mut buf, 0);
                    let _ = f.read_at(&mut buf, f.size() / 2);
                }
            }
        }
    }
}

/// Damages metadata but fixes up its checksum, so the parsers see the damage.
#[test]
fn survives_damaged_metadata() {
    let base = Arc::new(FileDevice::open(image(false).join("test.dmg")).unwrap());
    let probe = Arc::new(Patched { base: base.clone(), patches: HashMap::new(), seen: Mutex::default() });
    exercise(probe.clone());
    let mut blocks: Vec<u64> = probe.seen.lock().unwrap().iter().copied().collect();
    blocks.sort();
    assert!(blocks.len() > 20);

    let rounds: usize = thread::scope(|s| {
        let workers: Vec<_> = (1..=4)
            .map(|seed| (seed, &base, &blocks))
            .map(|(seed, base, blocks)| s.spawn(move || damage_rounds(seed, base, blocks)))
            .collect();
        workers.into_iter().map(|w| w.join().expect("driver panicked")).sum()
    });
    println!("{rounds} damaged images");
    assert!(rounds > 100);
}

fn damage_rounds(seed: u64, base: &Arc<FileDevice>, blocks: &[u64]) -> usize {
    let start = Instant::now();
    let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut next = |n: usize| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng % n as u64) as usize
    };
    let mut rounds = 0;
    while start.elapsed() < Duration::from_secs(5) {
        let offset = blocks[next(blocks.len())];
        let mut block = vec![0; 4096];
        base.read_at(&mut block, offset).unwrap();
        for _ in 0..1 + next(8) {
            // Favour headers and tables, where structure lives.
            let at = if next(2) == 0 { 8 + next(200) } else { 8 + next(4088) };
            block[at] = match next(3) {
                0 => 0xFF,
                1 => 0,
                _ => next(256) as u8,
            };
        }
        let sum = fletcher64(&block[8..]);
        block[..8].copy_from_slice(&sum.to_le_bytes());
        exercise(Arc::new(Patched {
            base: base.clone(),
            patches: HashMap::from([(offset, block)]),
            seen: Mutex::default(),
        }));
        rounds += 1;
    }
    rounds
}

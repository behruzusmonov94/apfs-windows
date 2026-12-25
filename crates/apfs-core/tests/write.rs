//! Changes real images at random and has Apple's `fsck_apfs` check the result.
#![cfg(target_os = "macos")]

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use apfs_core::{Container, Volume, Writer};
use vfs_core::{read_partitions, BlockDevice, Error, FileDevice, FileKind, FileSystem, Result, Slice};

/// Contents of a volume by path; `None` marks a directory.
type Model = BTreeMap<String, Option<Vec<u8>>>;

struct Rng(u64);

/// Set APFS_TEST_SEED to try other random sequences than the usual ones.
fn seeds() -> impl Iterator<Item = u64> {
    let base: u64 = std::env::var("APFS_TEST_SEED").map_or(0, |s| s.parse().unwrap());
    (1..=4).map(move |i| base * 4 + i)
}

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len.div_ceil(8))
            .flat_map(|_| {
                self.below(1);
                self.0.to_le_bytes()
            })
            .take(len)
            .collect()
    }
}

/// Copies just the APFS container out of the test image; fsck_apfs accepts such a file.
fn container_file(case_sensitive: bool, name: &str) -> PathBuf {
    let disk = Arc::new(FileDevice::open(common::image(case_sensitive).join("test.dmg")).unwrap());
    let part = read_partitions(&*disk).unwrap().into_iter().find(|p| p.type_guid == apfs_core::APFS_PARTITION_GUID);
    let part = part.unwrap();
    let mut data = vec![0; part.len as usize];
    Slice::new(disk, part.start, part.len).unwrap().read_at(&mut data, 0).unwrap();
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("write-{name}.img"));
    fs::write(&path, data).unwrap();
    path
}

fn fsck(path: &Path) -> std::result::Result<(), String> {
    let out = Command::new("/sbin/fsck_apfs").args(["-n", "-W"]).arg(path).output().unwrap();
    if out.status.success() {
        return Ok(());
    }
    Err(format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

fn open(dev: Arc<dyn BlockDevice>) -> Arc<Container> {
    Arc::new(Container::open(dev).unwrap())
}

fn writer(dev: &Arc<dyn BlockDevice>) -> Writer {
    Writer::open(open(dev.clone()), 0).unwrap()
}

fn read(vol: &Volume, id: u64) -> Vec<u8> {
    let f = vol.open(id).unwrap();
    let mut buf = vec![0; f.size() as usize];
    assert_eq!(f.read_at(&mut buf, 0).unwrap(), buf.len());
    buf
}

fn snapshot(vol: &Volume, dir: u64, prefix: &str, out: &mut Model) {
    let entries = vol.read_dir(dir).unwrap();
    assert_eq!(vol.metadata(dir).unwrap().links as usize, entries.len());
    assert!(vol.hash_mismatches(dir).unwrap().is_empty());
    for e in entries {
        let path = format!("{prefix}/{}", e.name);
        assert_eq!(vol.lookup(dir, &e.name).unwrap().id, e.id);
        match e.kind {
            FileKind::Directory => {
                out.insert(path.clone(), None);
                snapshot(vol, e.id, &path, out);
            }
            FileKind::File => {
                out.insert(path, Some(read(vol, e.id)));
            }
            _ => {}
        }
    }
}

fn model_of(dev: &Arc<dyn BlockDevice>) -> Model {
    let mut model = Model::new();
    let vol = open(dev.clone()).open_volume(0).unwrap();
    snapshot(&vol, vol.root(), "", &mut model);
    model
}

fn assert_same(found: &Model, expected: &Model) {
    let names = |m: &Model| m.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(found), names(expected));
    for (path, data) in found {
        assert!(*data == expected[path], "contents of {path}");
    }
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap()
}

fn resolve(w: &mut Writer, path: &str) -> u64 {
    path.split('/').filter(|p| !p.is_empty()).fold(w.root(), |dir, name| w.lookup(dir, name).unwrap())
}

const HARD_LINKS: [&str; 2] = ["/hello.txt", "/hard.txt"];

/// Applies one random change to both the writer and the model.
fn random_step(rng: &mut Rng, w: &mut Writer, model: &mut Model) {
    let system = |p: &str| p.starts_with("/.fseventsd");
    let pick = |rng: &mut Rng, model: &Model, dirs: bool| -> Option<String> {
        let all: Vec<_> = model.iter().filter(|(p, d)| d.is_none() == dirs && !system(p)).map(|(p, _)| p).collect();
        // Mostly recent, small directories and files, sometimes anything.
        (!all.is_empty()).then(|| all[rng.below(all.len())].clone())
    };
    let new_name = |rng: &mut Rng, model: &Model| {
        let dir = if rng.below(4) == 0 { String::new() } else { pick(rng, model, true).unwrap_or_default() };
        let stem =
            ["fayl", "Straße", "O‘zbek", "ΣΑΣ", "ﬁ", "é", "e\u{301}x", "a:b", "very-long-name-".repeat(14).leak()];
        format!("{dir}/{}{}", stem[rng.below(stem.len())], rng.below(100_000))
    };
    match rng.below(12) {
        0..=3 => {
            let path = new_name(rng, model);
            if model.contains_key(&path) {
                return;
            }
            let (dir, name) = split(&path);
            let dir = resolve(w, dir);
            let id = w.create_file(dir, name).unwrap();
            assert!(matches!(w.create_file(dir, name), Err(Error::AlreadyExists)));
            let len = [0, 1, 4095, 4096, 4097, 100_000, 3_000_000][rng.below(7)];
            let data = rng.bytes(len);
            w.write(id, 0, &data).unwrap();
            model.insert(path, Some(data));
        }
        4 => {
            let path = new_name(rng, model);
            if model.contains_key(&path) {
                return;
            }
            let (dir, name) = split(&path);
            let dir = resolve(w, dir);
            w.create_dir(dir, name).unwrap();
            model.insert(path, None);
        }
        5..=6 => {
            // Overwrite or extend anywhere, clones and sparse files included.
            let special = ["/big.bin", "/clone.bin", "/sparse.bin"].map(String::from);
            let path = match rng.below(3) {
                0 if special.iter().any(|s| model.contains_key(s)) => {
                    special.iter().filter(|s| model.contains_key(*s)).nth(rng.below(1)).unwrap().clone()
                }
                _ => pick(rng, model, false).unwrap(),
            };
            let id = resolve(w, &path);
            let size = model[&path].as_ref().unwrap().len();
            let at = rng.below(size + 20_000);
            let len = [1, 10, 4096, 9000, 300_000][rng.below(5)];
            let data = rng.bytes(len);
            match w.write(id, at as u64, &data) {
                Err(Error::Unsupported(why)) if why.contains("compressed file") => return,
                other => other.unwrap(),
            }
            for (p, content) in model.iter_mut() {
                if *p == path || HARD_LINKS.contains(&&*path) && HARD_LINKS.contains(&&**p) {
                    let content = content.as_mut().unwrap();
                    content.resize(content.len().max(at + len), 0);
                    content[at..at + len].copy_from_slice(&data);
                }
            }
        }
        7 => {
            let path = pick(rng, model, false).unwrap();
            let id = resolve(w, &path);
            let size = model[&path].as_ref().unwrap().len();
            let new = if rng.below(3) == 0 { size + rng.below(50_000) } else { rng.below(size + 1) };
            match w.truncate(id, new as u64) {
                Err(Error::Unsupported(why)) if why.contains("compressed file") => return,
                other => other.unwrap(),
            }
            for (p, content) in model.iter_mut() {
                if *p == path || HARD_LINKS.contains(&&*path) && HARD_LINKS.contains(&&**p) {
                    content.as_mut().unwrap().resize(new, 0);
                }
            }
        }
        8..=9 => {
            let path = pick(rng, model, rng.0.is_multiple_of(5)).unwrap();
            let (dir, name) = split(&path);
            let dir = resolve(w, dir);
            let children = model.keys().any(|p| p.starts_with(&format!("{path}/"))) || path == "/links";
            match w.remove(dir, name) {
                Err(Error::NotEmpty) => assert!(children),
                Err(Error::Unsupported(_)) => assert!(HARD_LINKS.contains(&&*path)),
                other => {
                    other.unwrap();
                    assert!(!children);
                    model.remove(&path);
                }
            }
        }
        _ => {
            let dirs = rng.below(3) == 0;
            let (Some(from), to) = (pick(rng, model, dirs), new_name(rng, model)) else { return };
            let ((dir, name), (new_dir, new_name)) = (split(&from), split(&to));
            let (dir, new_dir_id) = (resolve(w, dir), resolve(w, new_dir));
            let inside = format!("{to}/").starts_with(&format!("{from}/"));
            match w.rename(dir, name, new_dir_id, new_name) {
                Err(Error::AlreadyExists) => assert!(model.contains_key(&to)),
                Err(Error::Unsupported(_)) => assert!(inside || HARD_LINKS.contains(&&*from), "{from} -> {to}"),
                other => {
                    other.unwrap();
                    let moved: Vec<_> =
                        model.keys().filter(|p| **p == from || p.starts_with(&format!("{from}/"))).cloned().collect();
                    for p in moved {
                        let content = model.remove(&p).unwrap();
                        model.insert(format!("{to}{}", &p[from.len()..]), content);
                    }
                }
            }
        }
    }
}

fn random_changes(seed: u64, case_sensitive: bool, time: Duration) -> usize {
    let path = container_file(case_sensitive, &format!("random-{seed}"));
    fsck(&path).unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_image_for_writing(&path).unwrap());
    let mut model = model_of(&dev);
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let start = Instant::now();
    let mut commits = 0;
    while start.elapsed() < time {
        let mut w = writer(&dev);
        for _ in 0..1 + rng.below(40) {
            random_step(&mut rng, &mut w, &mut model);
        }
        w.commit().unwrap();
        commits += 1;
        if let Err(report) = fsck(&path) {
            panic!("seed {seed}, commit {commits}: {report}");
        }
        assert_same(&model_of(&dev), &model);
    }
    fs::remove_file(path).unwrap();
    commits
}

#[test]
fn random_changes_pass_fsck() {
    let commits: usize = thread::scope(|s| {
        let workers: Vec<_> =
            seeds().map(|seed| s.spawn(move || random_changes(seed, seed % 2 == 0, Duration::from_secs(10)))).collect();
        workers.into_iter().map(|w| w.join().expect("worker failed")).sum()
    });
    println!("{commits} commits checked by fsck_apfs");
    assert!(commits >= 8);
}

/// Deletes everything that can be deleted, shrinking every tree to a stub.
#[test]
fn delete_everything_and_refill() {
    let path = container_file(false, "empty");
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_image_for_writing(&path).unwrap());
    let mut w = writer(&dev);
    let vol = open(dev.clone()).open_volume(0).unwrap();
    fn clear(vol: &Volume, w: &mut Writer, dir: u64) {
        for e in vol.read_dir(dir).unwrap() {
            if e.kind == FileKind::Directory {
                clear(vol, w, e.id);
            }
            match w.remove(dir, &e.name) {
                Err(Error::Unsupported(_)) => assert!(e.name.starts_with('h')), // the hard links
                other => other.unwrap(),
            }
        }
    }
    clear(&vol, &mut w, vol.root());
    w.commit().unwrap();
    fsck(&path).unwrap();
    assert_eq!(model_of(&dev).len(), 2);

    let free = |dev: &Arc<dyn BlockDevice>| open(dev.clone()).open_volume(0).unwrap().space().unwrap().1;
    let before = free(&dev);
    assert!(before > 180 << 20);
    // Fill the disk completely, then make sure deleting still works.
    let mut n = 0;
    loop {
        let mut w = writer(&dev);
        let root = w.root();
        let id = w.create_file(root, &format!("fill{n}")).unwrap();
        match w.write(id, 0, &vec![n as u8; 30 << 20]) {
            Err(Error::NoSpace) => break,
            other => other.unwrap(),
        }
        w.commit().unwrap();
        n += 1;
    }
    assert!(n >= 5);
    fsck(&path).unwrap();
    for i in 0..n {
        let mut w = writer(&dev);
        let root = w.root();
        w.remove(root, &format!("fill{i}")).unwrap();
        w.commit().unwrap();
    }
    fsck(&path).unwrap();
    assert!(free(&dev) + (1 << 20) > before);
    fs::remove_file(path).unwrap();
}

#[derive(Clone)]
enum Op {
    Write(u64, Vec<u8>),
    Flush,
}

/// Passes writes on and remembers them, to replay an interrupted commit.
struct Recorder {
    inner: FileDevice,
    log: Mutex<Vec<Op>>,
}

impl BlockDevice for Recorder {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        self.log.lock().unwrap().push(Op::Write(offset, buf.to_vec()));
        self.inner.write_at(buf, offset)
    }
    fn flush(&self) -> Result<()> {
        self.log.lock().unwrap().push(Op::Flush);
        Ok(())
    }
}

/// Cuts the power at random moments. Writes since the last flush may or may not
/// have reached the disk, in any combination, and one may be torn.
fn power_cuts(seed: u64, time: Duration) -> (usize, usize) {
    let path = container_file(false, &format!("power-{seed}"));
    let crashed = path.with_extension("crashed");
    let mut rng = Rng(seed.wrapping_mul(0xD134_2543_DE82_EF95));
    let (mut old_seen, mut new_seen) = (0, 0);
    let start = Instant::now();
    let mut old = model_of(&(Arc::new(FileDevice::open(&path).unwrap()) as Arc<dyn BlockDevice>));
    while start.elapsed() < time {
        let before = path.with_extension("before");
        fs::copy(&path, &before).unwrap();
        let recorder =
            Arc::new(Recorder { inner: FileDevice::open_image_for_writing(&path).unwrap(), log: Mutex::default() });
        let dev: Arc<dyn BlockDevice> = recorder.clone();
        let mut new = old.clone();
        let mut w = writer(&dev);
        for _ in 0..1 + rng.below(15) {
            random_step(&mut rng, &mut w, &mut new);
        }
        w.commit().unwrap();
        let log = std::mem::take(&mut *recorder.log.lock().unwrap());

        for round in 0..8 {
            // Half the cuts fall in the last few operations, where it matters most.
            let cut = if round % 2 == 0 { rng.below(log.len() + 1) } else { log.len() - rng.below(log.len().min(8)) };
            let durable = log[..cut].iter().rposition(|op| matches!(op, Op::Flush)).unwrap_or(0);
            fs::copy(&before, &crashed).unwrap();
            let dev = FileDevice::open_image_for_writing(&crashed).unwrap();
            for (i, op) in log[..cut].iter().enumerate() {
                let Op::Write(offset, data) = op else { continue };
                if i < durable || rng.below(2) == 0 {
                    let torn = i >= durable && rng.below(8) == 0;
                    let len = if torn { data.len() / 512 / 2 * 512 } else { data.len() };
                    dev.write_at(&data[..len], *offset).unwrap();
                }
            }
            if let Err(report) = fsck(&crashed) {
                panic!("seed {seed}, power cut after {cut} of {} operations: {report}", log.len());
            }
            let found = model_of(&(Arc::new(dev) as Arc<dyn BlockDevice>));
            if found == new {
                new_seen += 1;
            } else {
                assert_same(&found, &old);
                old_seen += 1;
            }
        }
        old = new;
        fs::remove_file(before).unwrap();
    }
    fs::remove_file(path).unwrap();
    fs::remove_file(crashed).unwrap();
    (old_seen, new_seen)
}

#[test]
fn power_cuts_leave_old_or_new_state() {
    let (old, new) = thread::scope(|s| {
        let workers: Vec<_> = seeds().map(|seed| s.spawn(move || power_cuts(seed, Duration::from_secs(10)))).collect();
        workers.into_iter().map(|w| w.join().expect("worker failed")).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    });
    println!("{old} power cuts kept the old state, {new} the new one");
    assert!(old > 0 && new > 0);
}

/// Mounts a container file with macOS until dropped.
struct Mount(PathBuf);

impl Mount {
    fn new(image: &Path) -> Self {
        let dir = image.with_extension("mnt");
        fs::create_dir_all(&dir).unwrap();
        let args = ["attach", "-imagekey", "diskimage-class=CRawDiskImage", "-nobrowse", "-mountpoint"];
        let out = Command::new("hdiutil").args(args).arg(&dir).arg(image).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Self(dir)
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        for _ in 0..20 {
            if Command::new("hdiutil").arg("detach").arg(&self.0).output().is_ok_and(|o| o.status.success()) {
                let _ = fs::remove_dir(&self.0);
                return;
            }
            thread::sleep(Duration::from_millis(500));
        }
    }
}

/// macOS and this driver take turns changing the same volume.
fn alternate_with_macos(case_sensitive: bool) {
    let path = container_file(case_sensitive, &format!("turns-{case_sensitive}"));
    let open_image = || -> Arc<dyn BlockDevice> { Arc::new(FileDevice::open_image_for_writing(&path).unwrap()) };
    let mut model = model_of(&open_image());
    let mut rng = Rng(77);
    let mut aliases = Vec::new();
    for round in 0..3 {
        let dev = open_image();
        for _ in 0..3 {
            let mut w = writer(&dev);
            for _ in 0..40 {
                random_step(&mut rng, &mut w, &mut model);
            }
            w.commit().unwrap();
        }
        if round == 0 {
            // Names that fold or decompose; macOS finds them only if the hash is right.
            let mut w = writer(&dev);
            let root = w.root();
            let dir = w.create_dir(root, "unicode").unwrap();
            model.insert("/unicode".into(), None);
            let mut created = 0;
            for c in ('\u{A0}'..='\u{1FFFF}').filter(|c| c.to_lowercase().ne([*c]) || c.to_uppercase().ne([*c])) {
                for name in [format!("n{c}"), format!("n{c}").to_uppercase()] {
                    match w.create_file(dir, &name) {
                        Ok(_) => {
                            model.insert(format!("/unicode/{name}"), Some(Vec::new()));
                            created += 1;
                        }
                        // The same letter in another case or another encoding.
                        Err(Error::AlreadyExists) => aliases.push(name),
                        // Letters newer than our tables.
                        Err(Error::Unsupported(_)) => assert!(!case_sensitive),
                        Err(e) => panic!("{name}: {e}"),
                    }
                }
            }
            assert!(created > 1000);
            w.commit().unwrap();
        }
        drop(dev);
        fsck(&path).unwrap();

        let mount = Mount::new(&path);
        // While macOS has the image mounted, writing to it must be impossible.
        assert!(FileDevice::open_image_for_writing(&path).is_err());
        for (p, content) in &model {
            // macOS shows the colon of an APFS name as it is on this level.
            let at = PathBuf::from(format!("{}{p}", mount.0.display()));
            match content {
                None => assert!(at.is_dir(), "{p}"),
                Some(data) => assert!(fs::read(&at).unwrap_or_else(|e| panic!("{p}: {e}")) == *data, "{p}"),
            }
        }
        // Later rounds may rename or delete the files.
        for name in aliases.drain(..) {
            assert!(mount.0.join("unicode").join(&name).exists(), "{name}");
        }
        let mac = mount.0.join(format!("mac{round}"));
        fs::create_dir(&mac).unwrap();
        for i in 0..200 {
            fs::write(mac.join(format!("f{i}")), rng.bytes(i * 50)).unwrap();
        }
        fs::remove_file(mac.join("f7")).unwrap();
        drop(mount);
        fsck(&path).unwrap();
        // Adopt what macOS did, checking that it kept everything else.
        let now = model_of(&open_image());
        let system = |p: &str| p.starts_with("/.") || p.starts_with(&format!("/mac{round}"));
        for (p, content) in model.iter().filter(|(p, _)| !system(p)) {
            assert!(now.get(p) == Some(content), "{p} changed");
        }
        model = now;
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn macos_and_driver_take_turns() {
    thread::scope(|s| {
        for case_sensitive in [false, true] {
            s.spawn(move || alternate_with_macos(case_sensitive));
        }
    });
}

#[test]
fn failed_changes_cannot_be_committed() {
    let path = container_file(true, "failed");
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_image_for_writing(&path).unwrap());
    let before = model_of(&dev);
    let mut w = writer(&dev);
    let root = w.root();
    let id = w.create_file(root, "too-big").unwrap();
    // Larger than the disk: fails only after some of it was written.
    assert!(matches!(w.write(id, 0, &vec![1; 250 << 20]), Err(Error::NoSpace)));
    assert!(w.create_file(root, "another").is_err());
    assert!(w.commit().is_err());
    assert_same(&model_of(&dev), &before);

    // Opened for reading, nothing can be written at all.
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(&path).unwrap());
    let mut w = writer(&dev);
    w.create_dir(root, "d").unwrap();
    assert!(w.commit().is_err());
    fsck(&path).unwrap();
    fs::remove_file(path).unwrap();
}

/// Keeps writes in memory, on top of an image that stays as it is.
struct Overlay {
    base: Arc<FileDevice>,
    blocks: Mutex<BTreeMap<u64, Vec<u8>>>,
    /// Offsets of single-block reads, which is how metadata is read.
    seen: Mutex<BTreeSet<u64>>,
}

impl BlockDevice for Overlay {
    fn size(&self) -> u64 {
        self.base.size()
    }
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        self.base.read_at(buf, offset)?;
        if buf.len() == 4096 {
            self.seen.lock().unwrap().insert(offset);
        }
        let end = offset + buf.len() as u64;
        for (&at, block) in self.blocks.lock().unwrap().range(offset.saturating_sub(4095)..end) {
            let (from, to) = (at.max(offset), (at + 4096).min(end));
            buf[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&block[(from - at) as usize..(to - at) as usize]);
        }
        Ok(())
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        assert!(offset.is_multiple_of(4096) && offset + buf.len() as u64 <= self.size());
        for (i, block) in buf.chunks(4096).enumerate() {
            self.blocks.lock().unwrap().insert(offset + i as u64 * 4096, block.to_vec());
        }
        Ok(())
    }
}

fn change_everything(dev: Arc<dyn BlockDevice>) -> Result<()> {
    for round in 0..2 {
        let mut w = Writer::open(Arc::new(Container::open(dev.clone())?), 0)?;
        let root = w.root();
        // Errors are expected; what matters is that nothing panics or hangs.
        let results = [
            w.create_dir(root, &format!("d{round}")).map(drop),
            w.create_file(root, &format!("f{round}")).and_then(|id| w.write(id, 5000, &[1; 9000])),
            w.lookup(root, "clone.bin").and_then(|id| w.write(id, 1 << 20, &[2; 50_000])),
            w.lookup(root, "sparse.bin").and_then(|id| w.truncate(id, 100_000)),
            w.lookup(root, "many").and_then(|dir| w.remove(dir, &format!("f{}.txt", round + 1500))),
            w.lookup(root, "docs").and_then(|dir| w.rename(root, "big.bin", dir, &format!("b{round}"))),
            w.remove(root, "empty.txt"),
        ];
        drop(results);
        w.commit()?;
    }
    Ok(())
}

#[test]
fn damaged_images_do_not_panic_the_writer() {
    let path = container_file(false, "damaged");
    let base = Arc::new(FileDevice::open(&path).unwrap());
    let overlay = || Overlay { base: base.clone(), blocks: Mutex::default(), seen: Mutex::default() };
    let healthy = Arc::new(overlay());
    change_everything(healthy.clone()).unwrap();
    let blocks: Vec<u64> = healthy.seen.lock().unwrap().iter().copied().collect();
    assert!(blocks.len() > 40);

    let work = |seed: u64| {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let start = Instant::now();
        let mut rounds = 0;
        while start.elapsed() < Duration::from_secs(8) {
            let offset = blocks[rng.below(blocks.len())];
            let mut block = vec![0; 4096];
            base.read_at(&mut block, offset).unwrap();
            for _ in 0..1 + rng.below(6) {
                let range = [200, 400, 4088][rng.below(3)];
                let at = 8 + rng.below(range);
                block[at] = [0xFF, 0, rng.below(256) as u8][rng.below(3)];
            }
            let sum = apfs_core::fletcher64(&block[8..]);
            block[..8].copy_from_slice(&sum.to_le_bytes());
            let dev = overlay();
            dev.write_at(&block, offset).unwrap();
            let began = Instant::now();
            let _ = change_everything(Arc::new(dev));
            assert!(began.elapsed() < Duration::from_secs(5), "seed {seed}, round {rounds} was too slow");
            rounds += 1;
        }
        rounds
    };
    let rounds: usize = thread::scope(|s| {
        let work = &work;
        let workers: Vec<_> = seeds().map(|seed| s.spawn(move || work(seed))).collect();
        workers.into_iter().map(|w| w.join().expect("worker failed")).sum()
    });
    println!("{rounds} damaged images");
    fs::remove_file(path).unwrap();
}

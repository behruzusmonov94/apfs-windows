//! A large disk with very many files, checked by Apple's `fsck_apfs` and macOS.
//! Measures the speed too: `cargo test --release --test large -- --nocapture`.
#![cfg(target_os = "macos")]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::Instant,
};

use apfs_core::{Container, LiveVolume};
use vfs_core::{BlockDevice, FileDevice, FileSystem, WritableFileSystem};

const USERS: usize = 4;
const DIRS: usize = 25;

fn run(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{program} {args:?}: {text}{}", String::from_utf8_lossy(&out.stderr));
    text
}

/// Attaches an image for as long as this lives, and detaches it then.
struct Attached(String);

impl Attached {
    fn new(image: &Path, options: &[&str]) -> Self {
        let raw = ["attach", "-imagekey", "diskimage-class=CRawDiskImage", image.to_str().unwrap()];
        let text = run("hdiutil", &[&raw[..], options].concat());
        let disk = text.split_whitespace().next().unwrap().to_string();
        assert!(disk.starts_with("/dev/disk"));
        Self(disk)
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        for _ in 0..20 {
            if Command::new("hdiutil").args(["detach", &self.0]).output().is_ok_and(|o| o.status.success()) {
                return;
            }
            thread::sleep(std::time::Duration::from_millis(500));
        }
    }
}

/// An empty APFS container that takes almost no space on this disk.
fn empty_disk(name: &str, size: u64) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.img"));
    let _ = fs::remove_file(&path);
    fs::File::create(&path).unwrap().set_len(size).unwrap();
    let disk = Attached::new(&path, &["-nomount"]);
    // Never format anything but the image.
    assert!(run("diskutil", &["info", &disk.0]).contains("Disk Image"));
    run("newfs_apfs", &["-v", "Large", &disk.0]);
    path
}

fn content(user: usize, dir: usize, n: usize, version: usize) -> Vec<u8> {
    let len = [0, 90, 700, 3000, 4096, 9000, 20_000][(n * 7 + dir + version) % 7];
    let seed = (user * 1_000_003 + dir * 10_007 + n) * 4 + version;
    (0..len).map(|i| (((seed + i) * 31) >> 3) as u8).collect()
}

fn name(n: usize) -> String {
    format!("IMG_{n:05} nusxa.jpg")
}

#[test]
fn many_files_on_a_large_disk() {
    let files: usize = std::env::var("APFS_TEST_FILES").map_or(400, |n| n.parse().unwrap());
    let path = empty_disk("large", 2 << 40);
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_image_for_writing(&path).unwrap());
    let open = || LiveVolume::open(Arc::new(Container::open(dev.clone()).unwrap()), 0, |e| panic!("{e}")).unwrap();
    let live = open();
    let measure = |what: &str, count: usize, unit: &str, work: &(dyn Fn(usize) + Sync)| {
        let start = Instant::now();
        thread::scope(|s| (0..USERS).for_each(|user| drop(s.spawn(move || work(user)))));
        println!("{what}: {:.0} {unit}", count as f64 / start.elapsed().as_secs_f64());
    };
    let total = USERS * DIRS * files;

    let users: Vec<_> = (0..USERS).map(|u| live.create(live.root(), &format!("user{u}"), true).unwrap()).collect();
    measure("Creating", total, "files/s", &|u| {
        for d in 0..DIRS {
            let dir = live.create(users[u], &format!("dir{d}"), true).unwrap();
            for n in 0..files {
                let id = live.create(dir, &name(n), false).unwrap();
                live.write(id, 0, &content(u, d, n, 0)).unwrap();
            }
        }
    });
    let dir = |u: usize, d: usize| live.lookup(users[u], &format!("dir{d}")).unwrap().id;
    // Leaves holes everywhere, then fills them with files of other sizes.
    measure("Deleting", total / 2, "files/s", &|u| {
        for d in 0..DIRS {
            let dir = dir(u, d);
            (0..files).step_by(2).for_each(|n| live.remove(dir, &name(n)).unwrap());
        }
    });
    measure("Creating again", total / 2, "files/s", &|u| {
        for d in 0..DIRS {
            let dir = dir(u, d);
            for n in (0..files).step_by(2) {
                let id = live.create(dir, &name(n), false).unwrap();
                live.write(id, 0, &content(u, d, n, 1)).unwrap();
            }
        }
    });
    const PIECE: usize = 1 << 20;
    let pieces = 384;
    let piece = |u: usize, i: usize| vec![(u * 60 + i % 59) as u8 + 1; PIECE];
    measure("Writing", USERS * pieces * PIECE / 1_000_000, "MB/s", &|u| {
        let id = live.create(users[u], "video.mov", false).unwrap();
        (0..pieces).for_each(|i| live.write(id, (i * PIECE) as u64, &piece(u, i)).unwrap());
    });
    live.sync().unwrap();
    measure("Reading", USERS * pieces * PIECE / 1_000_000, "MB/s", &|u| {
        let file = live.open(live.lookup(users[u], "video.mov").unwrap().id).unwrap();
        let mut buf = vec![0; PIECE];
        for i in 0..pieces {
            assert_eq!(file.read_at(&mut buf, (i * PIECE) as u64).unwrap(), PIECE);
            assert!(buf == piece(u, i));
        }
    });
    drop(live);

    let start = Instant::now();
    run("/sbin/fsck_apfs", &["-n", "-W", path.to_str().unwrap()]);
    println!("fsck_apfs took {:.1} s", start.elapsed().as_secs_f64());
    drop(dev);

    // macOS itself finds every file, with the right contents.
    let mount = path.with_extension("mnt");
    fs::create_dir_all(&mount).unwrap();
    let disk = Attached::new(&path, &["-readonly", "-nobrowse", "-mountpoint", mount.to_str().unwrap()]);
    let top = &mount;
    thread::scope(|s| {
        for u in 0..USERS {
            s.spawn(move || {
                for d in 0..DIRS {
                    let dir = top.join(format!("user{u}/dir{d}"));
                    assert_eq!(fs::read_dir(&dir).unwrap().count(), files);
                    for n in 0..files {
                        let expected = content(u, d, n, (n + 1) % 2);
                        assert!(fs::read(dir.join(name(n))).unwrap() == expected, "{u}/{d}/{n}");
                    }
                }
                let video = fs::read(top.join(format!("user{u}/video.mov"))).unwrap();
                assert!(
                    video.chunks(PIECE).enumerate().all(|(i, c)| c == piece(u, i)) && video.len() == pieces * PIECE
                );
            });
        }
    });
    drop(disk);
    let _ = fs::remove_dir(&mount);
    fs::remove_file(&path).unwrap();
}

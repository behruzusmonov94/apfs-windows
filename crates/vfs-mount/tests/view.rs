//! Checks the Windows-side view of a real APFS image.
#![cfg(target_os = "macos")]

#[path = "../../apfs-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use apfs_core::{find_containers, LiveVolume};
use vfs_core::{Error, FileDevice};
use vfs_mount::view::{
    Options, View, ATTR_DIRECTORY, ATTR_HIDDEN, ATTR_NORMAL, ATTR_REPARSE_POINT, MAX_NAME, TAG_SYMLINK,
};

fn view(case_sensitive: bool) -> View {
    let dev = Arc::new(FileDevice::open(common::image(case_sensitive).join("test.dmg")).unwrap());
    let container = Arc::new(find_containers(dev).unwrap().pop().unwrap());
    let volume = container.open_volume(0).unwrap();
    let (total_bytes, free_bytes) = volume.space().unwrap();
    assert!(free_bytes > 0 && free_bytes < total_bytes && total_bytes < 200 << 20);
    let label = volume.info().name.clone();
    View::new(Arc::new(volume), Options { fs_name: "APFS".into(), label, total_bytes, free_bytes, case_sensitive })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[test]
fn paths() {
    let v = view(false);
    let root = v.find(&wide("\\")).unwrap();
    assert!(root.is_dir());
    assert_eq!(root.path, "\\");
    let leaf = v.find(&wide("\\DOCS\\deep\\A\\b\\c\\LEAF.txt")).unwrap();
    assert_eq!(leaf.path, "\\docs\\deep\\a\\b\\c\\leaf.txt");
    assert_eq!((leaf.info.file_size, leaf.info.allocation_size, leaf.info.attributes), (5, 4096, ATTR_NORMAL));
    // Between 2020 and 2100, in Windows time units.
    assert!((132_223_104_000_000_000..157_469_184_000_000_000).contains(&leaf.info.last_write_time));

    let error = |p: &str| v.find(&wide(p)).unwrap_err();
    assert!(matches!(error("\\none"), Error::NotFound));
    assert!(matches!(error("\\docs\\none"), Error::NotFound));
    assert!(matches!(error("\\none\\x"), Error::NotADirectory));
    assert!(matches!(error("\\hello.txt\\x"), Error::NotADirectory));
    assert!(matches!(v.find(&[b'\\' as u16, 0xD800]), Err(Error::NotFound)));
    assert!(matches!(view(true).find(&wide("\\HELLO.txt")), Err(Error::NotFound)));
}

#[test]
fn listing_resumes_after_any_entry() {
    let v = view(false);
    let dir = v.find(&wide("\\many")).unwrap();
    let all = v.list(&dir).unwrap();
    assert_eq!(all.len(), 3000);
    assert_eq!(View::after(&all, None).len(), 3000);
    for (i, e) in all.iter().enumerate() {
        assert_eq!(View::after(&all, Some(&e.name)).len(), 2999 - i);
    }
    let sizes: u64 = all.iter().map(|e| e.info.file_size).sum();
    assert_eq!(sizes, (1..=3000).map(|i| format!("file {i}\n").len() as u64).sum());
}

#[test]
fn unrepresentable_names() {
    let v = view(false);
    let dir = v.find(&wide("\\names")).unwrap();
    let entries = v.list(&dir).unwrap();
    assert_eq!(entries.len(), 5);
    for e in entries {
        let name = String::from_utf16(&e.name).unwrap();
        assert!(
            e.name.len() <= MAX_NAME && !name.contains([':', '?', '\\']) && !name.ends_with(['.', ' ']),
            "{name:?}"
        );
        let found = v.find(&wide(&format!("\\names\\{name}"))).unwrap();
        assert_eq!(found.info, e.info);
        // Each file contains its own original name.
        let mut buf = [0; 64];
        let n = v.fs.open(found.id).unwrap().read_at(&mut buf, 0).unwrap();
        let original = std::str::from_utf8(&buf[..n]).unwrap().trim_end_matches('\n');
        assert_eq!(vfs_core::winname::encode(original), name);
    }
}

#[test]
fn symbolic_links() {
    let v = view(false);
    let target = |path: &str| {
        let link = v.find(&wide(path)).unwrap();
        assert!(link.is_link() && !link.is_dir());
        assert_eq!(link.info.reparse_tag, TAG_SYMLINK);
        let data = v.reparse_data(&link).unwrap();
        let word = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]) as usize;
        assert_eq!(data[..4], TAG_SYMLINK.to_le_bytes());
        assert_eq!(word(4), data.len() - 8);
        let text = |offset: usize, len: usize| {
            let units: Vec<u16> =
                data[20 + offset..][..len].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16(&units).unwrap()
        };
        let (substitute, print) = (text(word(8), word(10)), text(word(12), word(14)));
        assert_eq!(substitute, print);
        (substitute, link.info.attributes & ATTR_DIRECTORY != 0)
    };
    assert_eq!(target("\\links\\file"), ("..\\hello.txt".into(), false));
    assert_eq!(target("\\links\\dir"), ("..\\docs\\deep\\..\\deep\\a".into(), true));
    assert_eq!(target("\\links\\absolute"), ("\\docs".into(), true));
    assert_eq!(target("\\links\\broken"), ("missing".into(), false));
    assert_eq!(target("\\links\\loop"), ("loop".into(), false));
    // WinFsp resolves links in the middle of a path; the view reports them as an obstacle.
    assert!(matches!(v.find(&wide("\\link\\a")), Err(Error::NotADirectory)));
    let links = v.list(&v.find(&wide("\\links")).unwrap()).unwrap();
    assert!(links.iter().all(|e| e.info.attributes & ATTR_REPARSE_POINT != 0));
}

#[test]
fn dot_files_are_hidden() {
    let v = view(false);
    for e in v.list(&v.find(&wide("\\")).unwrap()).unwrap() {
        assert_eq!(e.info.attributes & ATTR_HIDDEN != 0, e.name[0] == b'.' as u16);
    }
}

#[test]
fn changes() {
    let copy = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("view-changes.dmg");
    std::fs::copy(common::image(false).join("test.dmg"), &copy).unwrap();
    let dev = Arc::new(FileDevice::open_image_for_writing(&copy).unwrap());
    let container = Arc::new(find_containers(dev).unwrap().pop().unwrap());
    let live = Arc::new(LiveVolume::open(container, 0, |e| panic!("{e}")).unwrap());
    let options =
        Options { fs_name: "APFS".into(), label: "x".into(), total_bytes: 0, free_bytes: 0, case_sensitive: false };
    let v = View::writable(live, options);
    let w = v.writer().unwrap();

    let dir = v.create(&wide("\\Docs\\Yangi papka"), true).unwrap();
    assert!(dir.is_dir());
    assert_eq!(dir.path, "\\docs\\Yangi papka");
    // Private-use characters stand for those Windows forbids.
    let file = v.create(&wide("\\docs\\yangi PAPKA\\a\u{F03A}b.txt"), false).unwrap();
    assert_eq!(file.path, "\\docs\\Yangi papka\\a\u{F03A}b.txt");
    assert_eq!(v.fs.read_dir(dir.id).unwrap()[0].name, "a:b.txt");
    let error = |r: vfs_core::Result<_>| r.map(|_: vfs_mount::view::Node| ()).unwrap_err();
    assert!(matches!(error(v.create(&wide("\\docs\\YANGI papka"), false)), Error::AlreadyExists));
    assert!(matches!(error(v.create(&wide("\\none\\x"), false)), Error::NotADirectory));
    assert!(matches!(error(v.create(&wide("\\hello.txt\\x"), false)), Error::NotADirectory));

    w.write(file.id, 0, b"salom").unwrap();
    v.set_times(file.id, 0, 0, 132_223_104_000_000_000).unwrap();
    let info = v.refresh(&file).unwrap();
    assert_eq!((info.file_size, info.last_write_time), (5, 132_223_104_000_000_000));
    assert_eq!(info.creation_time, file.info.creation_time);

    assert!(matches!(v.check_remove(&wide("\\docs\\Yangi papka")), Err(Error::NotEmpty)));
    let from = wide("\\docs\\Yangi papka\\A\u{F03A}B.TXT");
    assert!(matches!(error(v.rename(&from, &wide("\\empty.txt"), false)), Error::AlreadyExists));
    let moved = v.rename(&from, &wide("\\Empty.TXT"), true).unwrap();
    assert_eq!((moved.id, &*moved.path, moved.info.file_size), (file.id, "\\Empty.TXT", 5));
    // Only the spelling changes.
    assert_eq!(v.rename(&wide("\\empty.txt"), &wide("\\bo\u{F03F}sh.txt"), false).unwrap().path, "\\bo\u{F03F}sh.txt");
    assert_eq!(v.rename(&wide("\\BO\u{F03F}SH.txt"), &wide("\\Bo\u{F03F}sh.txt"), false).unwrap().id, file.id);
    v.check_remove(&wide("\\docs\\Yangi papka")).unwrap();
    v.remove(&wide("\\docs\\Yangi papka")).unwrap();
    assert!(matches!(v.find(&wide("\\docs\\Yangi papka")), Err(Error::NotFound)));
    let (total, free) = v.space().unwrap();
    assert!(free > 0 && free < total);

    // Windows grows a file first and brings the data later, so growing must fail
    // when the data would not fit any more, also next to other growing files.
    let ids = ["\\one", "\\two"].map(|p| v.create(&wide(p), false).unwrap().id);
    ids.iter().for_each(|&id| v.opened(id));
    let piece = vec![1; 1 << 20];
    let mut sizes = [0; 2];
    let error = loop {
        let i = (sizes[0] > sizes[1]) as usize;
        match v.set_size(ids[i], sizes[i] + piece.len() as u64) {
            Ok(()) => sizes[i] += piece.len() as u64,
            Err(e) => break e,
        }
    };
    assert!(matches!(error, Error::NoSpace));
    let (_, left) = v.space().unwrap();
    assert!(left < 16 << 20 && sizes[0] + sizes[1] + left > free - (1 << 20), "{left} of {free}");
    assert!(matches!(v.check_size(ids[0], sizes[0] + (16 << 20)), Err(Error::NoSpace)));
    let other = v.create(&wide("\\other"), false).unwrap().id;
    assert!(matches!(v.write(other, 0, &vec![0; 16 << 20], false), Err(Error::NoSpace)));
    // Small changes still work, and everything promised fits.
    v.write(file.id, 0, b"more", true).unwrap();
    for (id, size) in ids.into_iter().zip(sizes) {
        let pieces = (0..size as usize / piece.len()).rev();
        pieces.for_each(|i| v.write(id, (i * piece.len()) as u64, &piece, true).unwrap());
        v.closed(id);
    }
    v.writer().unwrap().sync().unwrap();
    drop(v);
    std::fs::remove_file(copy).unwrap();

    assert!(view(false).create(&wide("\\new"), false).is_err());
}

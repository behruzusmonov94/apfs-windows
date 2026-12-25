//! Commands that change a volume.

use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use apfs_core::Writer;
use vfs_core::{winname, BlockDevice, Error, FileDevice, FileId, FileKind, FileSystem, Result};

use crate::{
    choose,
    copy::{Report, BUFFER},
    Source, Target,
};

/// Large files are deleted in steps of this size, to keep transactions small.
const DELETE_STEP: u64 = 1 << 30;

/// A series of transactions on one volume.
struct Session<'a> {
    source: &'a Source,
    dev: Arc<dyn BlockDevice>,
    writer: Writer,
}

impl<'a> Session<'a> {
    fn open(target: &'a Target) -> Result<Self> {
        let source = &target.source;
        let dev: Arc<dyn BlockDevice> = Arc::new(if target.real_disk {
            open_real_disk(source)?
        } else {
            FileDevice::open_image_for_writing(&source.disk)?
        });
        let writer = begin(source, &dev)?;
        Ok(Self { source, dev, writer })
    }

    /// Makes changes permanent if enough have piled up. Ids stay valid.
    fn checkpoint(self) -> Result<Self> {
        if !self.writer.should_commit() {
            return Ok(self);
        }
        self.writer.commit()?;
        // Nothing may be cached across a commit, so everything is reopened.
        let writer = begin(self.source, &self.dev)?;
        Ok(Self { writer, ..self })
    }

    /// Splits a path into its existing parent directory and the last name.
    fn parent<'p>(&mut self, path: &'p str) -> Result<(FileId, &'p str)> {
        let path = path.trim_end_matches('/');
        let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path));
        if name.is_empty() {
            return Err(Error::Unsupported("changing the root directory".into()));
        }
        let mut dir = self.writer.root();
        for part in dirs.split('/').filter(|p| !p.is_empty()) {
            dir = self.writer.lookup(dir, part)?;
        }
        Ok((dir, name))
    }
}

#[cfg(windows)]
fn open_real_disk(source: &Source) -> Result<FileDevice> {
    FileDevice::open_disk_for_writing(&source.disk)
}

#[cfg(not(windows))]
fn open_real_disk(_: &Source) -> Result<FileDevice> {
    Err(Error::Unsupported("writing to real disks on this system; macOS can do that itself".into()))
}

fn begin(source: &Source, dev: &Arc<dyn BlockDevice>) -> Result<Writer> {
    let (container, volume) = choose(source, dev.clone())?;
    Writer::open(container, volume)
}

pub fn mkdir(target: &Target, path: &str) -> Result<()> {
    let mut s = Session::open(target)?;
    let (dir, name) = s.parent(path)?;
    s.writer.create_dir(dir, name)?;
    s.writer.commit()
}

pub fn mv(target: &Target, path: &str, new_path: &str) -> Result<()> {
    let mut s = Session::open(target)?;
    let (dir, name) = s.parent(path)?;
    let (new_dir, new_name) = s.parent(new_path)?;
    s.writer.rename(dir, name, new_dir, new_name)?;
    s.writer.commit()
}

pub fn rm(target: &Target, path: &str, recursive: bool) -> Result<()> {
    let mut s = Session::open(target)?;
    let (dir, name) = s.parent(path)?;
    let (container, volume) = choose(&target.source, s.dev.clone())?;
    let vol = container.open_volume(volume)?;
    let top = vol.lookup(dir, name)?;

    // List everything first; children come after their parents.
    let mut all = vec![(dir, top.name, top.id, top.kind)];
    let mut next = 0;
    while recursive && next < all.len() {
        let (_, _, id, kind) = all[next];
        if kind == FileKind::Directory {
            all.extend(vol.read_dir(id)?.into_iter().map(|e| (id, e.name, e.id, e.kind)));
        }
        next += 1;
    }
    for (dir, name, id, kind) in all.into_iter().rev() {
        if kind == FileKind::File {
            let meta = vol.metadata(id)?;
            let mut size = meta.size;
            // Hard links are refused by `remove`, so do not cut those off.
            while size > DELETE_STEP && meta.links == 1 {
                size -= DELETE_STEP;
                s.writer.truncate(id, size)?;
                s = s.checkpoint()?;
            }
        }
        s.writer.remove(dir, &name)?;
        s = s.checkpoint()?;
    }
    s.writer.commit()
}

/// Copies a local file or tree to `path`, which must not exist yet.
pub fn put(target: &Target, from: &Path, path: &str) -> Result<Report> {
    let mut report = Report { files: 0, bytes: 0, errors: Vec::new() };
    let mut s = Session::open(target)?;
    let (dir, name) = s.parent(path)?;
    let mut pending = vec![(from.to_path_buf(), dir, name.to_owned())];
    while let Some((from, dir, name)) = pending.pop() {
        // Problems with a local file skip that file; problems with the volume end the copy.
        let local = match Local::open(&from) {
            Ok(local) => local,
            Err(e) => {
                report.errors.push(format!("{}: {e}", from.display()));
                continue;
            }
        };
        match local {
            Local::Directory(entries) => {
                let id = s.writer.create_dir(dir, &name)?;
                for path in entries {
                    match path.file_name().and_then(|n| n.to_str()) {
                        Some(n) => {
                            let name = if cfg!(windows) { winname::decode(n) } else { n.to_owned() };
                            pending.push((path, id, name));
                        }
                        None => report.errors.push(format!("{}: name is not valid Unicode", path.display())),
                    }
                }
            }
            Local::File(mut file, modified) => {
                let id = s.writer.create_file(dir, &name)?;
                let mut buf = vec![0; file.metadata()?.len().clamp(1, BUFFER) as usize];
                let mut size = 0;
                let failure = loop {
                    match fill(&mut file, &mut buf) {
                        Ok(0) => break None,
                        Ok(n) => {
                            s.writer.write(id, size, &buf[..n])?;
                            size += n as u64;
                            s = s.checkpoint()?;
                        }
                        Err(e) => break Some(e),
                    }
                };
                if let Some(e) = failure {
                    s.writer.remove(dir, &name)?;
                    report.errors.push(format!("{}: {e}", from.display()));
                    continue;
                }
                s.writer.set_times(id, None, modified)?;
                report.files += 1;
                report.bytes += size;
            }
        }
        s = s.checkpoint()?;
    }
    s.writer.commit()?;
    Ok(report)
}

enum Local {
    Directory(Vec<PathBuf>),
    File(File, Option<u64>),
}

impl Local {
    fn open(path: &Path) -> Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        if meta.is_dir() {
            let entries = fs::read_dir(path)?.map(|e| Ok(e?.path())).collect::<Result<_>>()?;
            return Ok(Self::Directory(entries));
        }
        if !meta.is_file() {
            return Err(Error::Unsupported("copying links and special files".into()));
        }
        let since_epoch = |t: SystemTime| Some(t.duration_since(UNIX_EPOCH).ok()?.as_nanos() as u64);
        Ok(Self::File(File::open(path)?, meta.modified().ok().and_then(since_epoch)))
    }
}

/// Reads until `buf` is full or the file ends.
fn fill(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match file.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(more) => n += more,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

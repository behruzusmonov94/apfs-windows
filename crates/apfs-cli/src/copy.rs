//! Copying out of a volume.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, SystemTime},
};

use vfs_core::{winname, Error, FileHandle, FileId, FileKind, FileSystem, Metadata, Result};

pub const BUFFER: u64 = 4 << 20;

pub struct Report {
    pub files: usize,
    pub bytes: u64,
    pub errors: Vec<String>,
}

pub fn stream(file: &dyn FileHandle, out: &mut dyn Write) -> Result<u64> {
    let mut buf = vec![0; file.size().min(BUFFER) as usize];
    let mut pos = 0;
    while pos < file.size() {
        let n = file.read_at(&mut buf, pos)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        pos += n as u64;
    }
    Ok(pos)
}

/// Copies `id` to `dest`. Only ever creates new files and directories, so a
/// crafted image cannot overwrite anything or write through a symlink.
pub fn tree(fs: &dyn FileSystem, id: FileId, dest: &Path) -> Result<Report> {
    let mut files = Vec::new();
    let mut errors = Vec::new();
    let meta = fs.metadata(id)?;
    if meta.kind == FileKind::Directory {
        fs::create_dir(dest)?;
        let mut pending = vec![(id, dest.to_path_buf(), vec![id])];
        while let Some((dir, path, ancestors)) = pending.pop() {
            let entries = match fs.read_dir(dir) {
                Ok(entries) => entries,
                Err(e) => {
                    errors.push(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            for entry in entries {
                let Some(name) = host_name(&entry.name) else {
                    errors.push(format!("{}: unsafe file name {:?}", path.display(), entry.name));
                    continue;
                };
                let target = path.join(name);
                let result = match entry.kind {
                    FileKind::Directory if ancestors.contains(&entry.id) => {
                        Err(Error::Corrupt("directory contains itself".into()))
                    }
                    FileKind::Directory => fs::create_dir(&target).map_err(Error::from).map(|()| {
                        let mut ancestors = ancestors.clone();
                        ancestors.push(entry.id);
                        pending.push((entry.id, target.clone(), ancestors));
                    }),
                    FileKind::Symlink => fs.read_link(entry.id).and_then(|to| Ok(symlink(&to, &target)?)),
                    FileKind::File => {
                        files.push((entry.id, target.clone()));
                        Ok(())
                    }
                    FileKind::Other => Err(Error::Unsupported("special file".into())),
                };
                if let Err(e) = result {
                    errors.push(format!("{}: {e}", target.display()));
                }
            }
        }
    } else {
        files.push((id, dest.to_path_buf()));
    }

    let (next, bytes, errors) = (AtomicUsize::new(0), AtomicU64::new(0), Mutex::new(errors));
    let failed = AtomicUsize::new(0);
    let workers = thread::available_parallelism().map_or(4, |n| n.get()).min(8);
    thread::scope(|s| {
        for _ in 0..workers.min(files.len()) {
            s.spawn(|| {
                while let Some((id, path)) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    match copy_file(fs, *id, path) {
                        Ok(n) => {
                            bytes.fetch_add(n, Ordering::Relaxed);
                        }
                        Err(e) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            errors.lock().unwrap().push(format!("{}: {e}", path.display()));
                        }
                    }
                }
            });
        }
    });
    Ok(Report {
        files: files.len() - failed.into_inner(),
        bytes: bytes.into_inner(),
        errors: errors.into_inner().unwrap(),
    })
}

fn copy_file(fs: &dyn FileSystem, id: FileId, path: &PathBuf) -> Result<u64> {
    let meta = fs.metadata(id)?;
    let src = fs.open(id)?;
    let mut out = File::create_new(path)?;
    let n = stream(&*src, &mut out)?;
    set_attributes(&out, &meta)?;
    Ok(n)
}

fn set_attributes(file: &File, meta: &Metadata) -> io::Result<()> {
    if let Ok(ns) = u64::try_from(meta.modified) {
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_nanos(ns))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Never carry setuid/setgid bits over from a foreign disk.
        file.set_permissions(fs::Permissions::from_mode(meta.mode & 0o777))?;
    }
    Ok(())
}

/// Turns an APFS name into one that is safe on this system.
fn host_name(name: &str) -> Option<String> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return None;
    }
    if !cfg!(windows) {
        return Some(name.to_owned());
    }
    (!winname::is_reserved(name)).then(|| winname::encode(name))
}

#[cfg(unix)]
fn symlink(to: &str, at: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(to, at)
}

#[cfg(windows)]
fn symlink(_: &str, _: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "symbolic link skipped"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_names_are_rejected() {
        for bad in ["", ".", "..", "a/b", "a\0"] {
            assert_eq!(host_name(bad), None);
        }
    }
}

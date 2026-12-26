//! A volume that is read and changed at the same time, for a mounted drive.
//!
//! All changes go through one [`Writer`], and readers see its pending state.
//! It commits every few seconds, so a crash or an unplugged disk costs at most
//! the changes since then and never the volume.

use std::{
    cmp::Ordering,
    io,
    sync::{Arc, Condvar, Mutex, MutexGuard, RwLock},
    thread,
    time::{Duration, Instant},
};

use vfs_core::{
    BlockDevice, DirEntry, Error, FileHandle, FileId, FileKind, FileSystem, Metadata, Result, Times, WritableFileSystem,
};

use crate::{
    btree::Visit,
    container::Container,
    volume::{Source, Volume},
    writer::Writer,
    VolumeInfo,
};

/// Files from this size on are replaced in several steps.
const LARGE: u64 = 256 << 20;

/// In case nobody says that the computer woke up again.
const MAX_PAUSE: Duration = Duration::from_secs(30);

const COMMIT_AFTER: Duration = Duration::from_secs(3);

struct State {
    /// None once not even reading is possible.
    writer: Option<Writer>,
    /// Set for good after a failure that lost changes, with its cause.
    failed: Option<(io::ErrorKind, String)>,
    /// Since when everything waits for [`LiveVolume::resume`].
    paused: Option<Instant>,
    /// Another computer may have changed the disk; look before using it.
    verify: bool,
    /// When the oldest pending change was made.
    pending_since: Option<Instant>,
}

pub(crate) struct Shared {
    dev: Arc<dyn BlockDevice>,
    index: usize,
    state: Mutex<State>,
    resumed: Condvar,
    /// Held for reading while file contents are read without holding `state`, so
    /// that their blocks cannot be freed and used again. Locked after `state`.
    contents: RwLock<()>,
}

fn unusable() -> Error {
    io::Error::other("the volume can no longer be used after an earlier error").into()
}

impl State {
    fn check(&self) -> Result<()> {
        match &self.failed {
            Some((kind, cause)) => Err(io::Error::new(*kind, cause.clone()).into()),
            None => Ok(()),
        }
    }
}

impl Shared {
    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        let mut state = self.state.lock().map_err(|_| unusable())?;
        while let Some(since) = state.paused {
            let left = MAX_PAUSE.saturating_sub(since.elapsed());
            if left.is_zero() {
                state.paused = None;
            } else {
                state = self.resumed.wait_timeout(state, left).map_err(|_| unusable())?.0;
            }
        }
        if state.verify {
            let found = Container::open(self.dev.clone())?.xid;
            state.verify = false;
            if state.writer.as_ref().is_some_and(|w| w.last_transaction() != found) {
                // Everything known about the disk is outdated, so not even reading is safe.
                state.writer = None;
                state.pending_since = None;
                let cause = "the disk was changed by another computer while this one slept".into();
                state.failed = Some((io::ErrorKind::StaleNetworkFileHandle, cause));
            }
        }
        Ok(state)
    }

    pub fn scan(&self, position: &dyn Fn(&[u8]) -> Ordering, visit: &mut Visit<'_>) -> Result<()> {
        self.lock()?.writer.as_mut().ok_or_else(unusable)?.scan(position, visit)
    }

    pub fn open(self: &Arc<Self>, id: FileId) -> LiveFile {
        LiveFile { shared: self.clone(), id }
    }

    fn read(&self, id: FileId, buf: &mut [u8], offset: u64) -> Result<usize> {
        let mut state = self.lock()?;
        let pieces = state.writer.as_mut().ok_or_else(unusable)?.locate(id, offset, buf.len() as u64)?;
        let _in_use = self.contents.read().map_err(|_| unusable())?;
        drop(state);
        let mut done = 0;
        for (len, position) in pieces {
            let part = &mut buf[done..done + len as usize];
            match position {
                Some(p) => self.dev.read_at(part, p)?,
                None => part.fill(0),
            }
            done += len as usize;
        }
        Ok(done)
    }

    /// Runs one change, committing before it if that frees space it needs, and
    /// after it if much is pending.
    fn change<T>(&self, mut run: impl FnMut(&mut Writer) -> Result<T>) -> Result<T> {
        let mut state = self.lock()?;
        state.check()?;
        let _exclusive = self.contents.write().map_err(|_| unusable())?;
        let writer = state.writer.as_mut().ok_or_else(unusable)?;
        let mut result = run(writer);
        if matches!(result, Err(Error::NoSpace)) && !writer.is_broken() && writer.is_dirty() {
            // Blocks freed since the last commit can be used after the next one.
            self.commit(&mut state)?;
            result = run(state.writer.as_mut().ok_or_else(unusable)?);
        }
        let writer = state.writer.as_mut().ok_or_else(unusable)?;
        if writer.is_broken() {
            if let Err(e) = &result {
                self.give_up(&mut state, e);
            }
            return result;
        }
        if writer.is_dirty() {
            let crowded = writer.should_commit();
            state.pending_since.get_or_insert_with(Instant::now);
            if crowded {
                self.commit(&mut state)?;
            }
        }
        result
    }

    fn commit(&self, state: &mut State) -> Result<()> {
        state.pending_since = None;
        match state.writer.take().ok_or_else(unusable)?.commit_and_continue() {
            Ok(next) => {
                state.writer = Some(next);
                Ok(())
            }
            Err(e) => {
                self.give_up(state, &e);
                Err(e)
            }
        }
    }

    /// Goes back to what is on disk and refuses further changes.
    fn give_up(&self, state: &mut State, cause: &Error) {
        state.failed = Some((io::ErrorKind::ReadOnlyFilesystem, cause.to_string()));
        state.pending_since = None;
        state.writer = None;
        state.writer = Container::open(self.dev.clone()).and_then(|c| Writer::open(Arc::new(c), self.index)).ok();
    }

    fn sync(&self, only_older_than: Duration) -> Result<()> {
        let mut state = self.lock()?;
        self.sync_locked(&mut state, only_older_than)
    }

    fn sync_locked(&self, state: &mut State, only_older_than: Duration) -> Result<()> {
        state.check()?;
        if state.pending_since.is_some_and(|t| t.elapsed() >= only_older_than) {
            let _exclusive = self.contents.write().map_err(|_| unusable())?;
            self.commit(state)?;
        }
        Ok(())
    }

    fn has_failed(&self) -> bool {
        self.state.lock().map_or(true, |s| s.failed.is_some())
    }

    fn resume(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.paused = None;
        }
        self.resumed.notify_all();
    }
}

pub(crate) struct LiveFile {
    shared: Arc<Shared>,
    id: FileId,
}

impl FileHandle for LiveFile {
    fn size(&self) -> u64 {
        let size = || self.shared.lock()?.writer.as_mut().ok_or_else(unusable)?.size(self.id);
        size().unwrap_or(0)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        self.shared.read(self.id, buf, offset)
    }
}

pub struct LiveVolume {
    shared: Arc<Shared>,
    reader: Volume,
}

impl LiveVolume {
    /// Opens a volume for reading and writing. Nothing else may write to it.
    ///
    /// `on_failure` is called at most once, if changes are lost because writing
    /// them failed. The volume then stays readable if possible.
    pub fn open(
        container: Arc<Container>,
        volume: usize,
        on_failure: impl FnOnce(Error) + Send + 'static,
    ) -> Result<Self> {
        let info = container.volume_info(volume)?;
        let mut writer = Writer::open(container.clone(), volume)?;
        writer.keep_times = true;
        let shared = Arc::new(Shared {
            dev: container.dev.clone(),
            index: volume,
            state: Mutex::new(State {
                writer: Some(writer),
                failed: None,
                paused: None,
                verify: false,
                pending_since: None,
            }),
            resumed: Condvar::new(),
            contents: RwLock::new(()),
        });
        let weak = Arc::downgrade(&shared);
        thread::spawn(move || {
            while let Some(shared) = weak.upgrade() {
                match shared.sync(COMMIT_AFTER) {
                    // Without a failure the disk is just not ready yet after sleeping.
                    Err(e) if shared.has_failed() => return on_failure(e),
                    _ => {}
                }
                drop(shared);
                thread::sleep(Duration::from_millis(500));
            }
        });
        let reader = Volume::new(container, info, Source::Live(shared.clone()));
        Ok(Self { shared, reader })
    }

    /// Saves everything and holds back all further use until [`LiveVolume::resume`],
    /// for when the computer goes to sleep. The disk may be used elsewhere meanwhile;
    /// if that changed it, this volume fails instead of damaging it.
    pub fn pause(&self) -> Result<()> {
        let mut state = self.shared.lock()?;
        let result = self.shared.sync_locked(&mut state, Duration::ZERO);
        state.paused = Some(Instant::now());
        state.verify = true;
        result
    }

    pub fn resume(&self) {
        self.shared.resume();
    }

    pub fn info(&self) -> &VolumeInfo {
        self.reader.info()
    }
}

impl FileSystem for LiveVolume {
    fn root(&self) -> FileId {
        self.reader.root()
    }
    fn metadata(&self, id: FileId) -> Result<Metadata> {
        self.reader.metadata(id)
    }
    fn lookup(&self, dir: FileId, name: &str) -> Result<DirEntry> {
        self.reader.lookup(dir, name)
    }
    fn read_dir(&self, dir: FileId) -> Result<Vec<DirEntry>> {
        self.reader.read_dir(dir)
    }
    fn open(&self, id: FileId) -> Result<Box<dyn FileHandle>> {
        self.reader.open(id)
    }
    fn read_link(&self, id: FileId) -> Result<String> {
        self.reader.read_link(id)
    }
}

impl WritableFileSystem for LiveVolume {
    fn space(&self) -> Result<(u64, u64)> {
        self.shared.lock()?.writer.as_ref().ok_or_else(unusable)?.space()
    }

    fn has_room(&self, bytes: u64) -> Result<bool> {
        let mut state = self.shared.lock()?;
        state.check()?;
        let fits = |state: &State| Ok::<_, Error>(state.writer.as_ref().ok_or_else(unusable)?.has_room_for(bytes));
        if !fits(&state)? && state.writer.as_ref().is_some_and(Writer::is_dirty) {
            // Blocks freed since the last commit can be used after the next one.
            let _exclusive = self.shared.contents.write().map_err(|_| unusable())?;
            self.shared.commit(&mut state)?;
        }
        fits(&state)
    }

    fn create(&self, dir: FileId, name: &str, is_dir: bool) -> Result<FileId> {
        self.shared.change(|w| if is_dir { w.create_dir(dir, name) } else { w.create_file(dir, name) })
    }

    fn write(&self, id: FileId, offset: u64, data: &[u8]) -> Result<()> {
        self.shared.change(|w| w.write(id, offset, data))
    }

    fn set_size(&self, id: FileId, size: u64) -> Result<()> {
        while self.shared.change(|w| w.shrink(id, size))? {}
        self.shared.change(|w| w.truncate(id, size))
    }

    fn set_times(&self, id: FileId, times: Times) -> Result<()> {
        self.shared.change(|w| w.set_times(id, times))
    }

    fn check_remove(&self, dir: FileId, name: &str) -> Result<()> {
        let mut state = self.shared.lock()?;
        state.check()?;
        state.writer.as_mut().ok_or_else(unusable)?.check_remove(dir, name)
    }

    fn remove(&self, dir: FileId, name: &str) -> Result<()> {
        self.check_remove(dir, name)?;
        let entry = self.lookup(dir, name)?;
        while entry.kind == FileKind::File && self.shared.change(|w| w.shrink(entry.id, 0))? {}
        self.shared.change(|w| w.remove(dir, name))
    }

    fn rename(&self, dir: FileId, name: &str, new_dir: FileId, new_name: &str, replace: bool) -> Result<()> {
        let old = if replace { self.lookup(new_dir, new_name).ok() } else { None };
        let size = old.as_ref().filter(|o| o.kind == FileKind::File).map(|o| self.metadata(o.id)).transpose()?;
        let (Some(old), Some(LARGE..)) = (old, size.map(|m| m.size)) else {
            return self.shared.change(|w| w.rename(dir, name, new_dir, new_name, replace));
        };
        let source = self.lookup(dir, name)?;
        if source.id == old.id || source.kind == FileKind::Directory {
            return self.shared.change(|w| w.rename(dir, name, new_dir, new_name, replace));
        }
        // Deleting a large file takes several commits, but either the old or the
        // new file must have this name at any time. So first move the old one away.
        self.check_remove(new_dir, &old.name)?;
        let aside = format!(".apfs-replaced-{}", old.id);
        self.shared.change(|w| {
            w.rename(new_dir, &old.name, new_dir, &aside, false)?;
            w.rename(dir, name, new_dir, new_name, false).or_else(|e| {
                if !w.is_broken() {
                    w.rename(new_dir, &aside, new_dir, &old.name, false)?;
                }
                Err(e)
            })
        })?;
        self.remove(new_dir, &aside)
    }

    fn sync(&self) -> Result<()> {
        self.shared.sync(Duration::ZERO)
    }
}

impl Drop for LiveVolume {
    fn drop(&mut self) {
        self.shared.resume();
        // Callers that want to know about errors call `sync` themselves.
        let _ = self.shared.sync(Duration::ZERO);
    }
}

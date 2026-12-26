//! Windows-only commands: finding disks and opening a volume as a drive.

use std::{
    io::{self, Write},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

use apfs_core::{find_containers, Container, LiveVolume, VolumeInfo};
use vfs_core::{Error, FileDevice, Result, WritableFileSystem};
use vfs_mount::{
    first_free_drive,
    view::{Options, View},
    Mount, WINFSP_NOTICE,
};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

use crate::{change::open_for_writing, choose, Target};

/// All disks of this computer. Those that cannot be opened come with the reason.
pub fn physical_drives() -> impl Iterator<Item = (String, Result<FileDevice>)> {
    (0..64).filter_map(|n| {
        let path = format!(r"\\.\PhysicalDrive{n}");
        match FileDevice::open(&path) {
            // No such disk, or a card reader without a card.
            Err(Error::Io(e)) if e.kind() != io::ErrorKind::PermissionDenied => None,
            other => Some((path, other)),
        }
    })
}

pub fn disks(out: &mut dyn Write) -> Result<()> {
    let mut found = false;
    for (path, device) in physical_drives() {
        let device = device
            .map_err(|_| Error::unsupported("reading disks needs Administrator rights; use an elevated terminal"))?;
        let containers = match find_containers(Arc::new(device)) {
            Ok(containers) => containers,
            Err(e) => {
                writeln!(out, "{path}: {e}")?;
                continue;
            }
        };
        for container in containers {
            for v in container.volumes()? {
                found = true;
                let note = if v.encrypted { " (encrypted, not supported yet)" } else { "" };
                writeln!(out, "{path}: {}, {} MiB{note}", v.name.escape_debug(), container.size() >> 20)?;
            }
        }
    }
    if !found {
        writeln!(out, "No APFS volumes found.")?;
    }
    Ok(())
}

/// A volume that is open as a drive.
pub struct Opened {
    // Dropped first: closing the drive still writes to the volume.
    pub mount: Mount,
    live: Option<Arc<LiveVolume>>,
    pub info: VolumeInfo,
}

impl Opened {
    pub fn new(
        container: &Arc<Container>,
        volume: usize,
        drive: Option<&str>,
        write: bool,
        on_failure: impl FnOnce(Error) + Send + 'static,
    ) -> Result<Self> {
        let drive = match drive {
            Some(d) => d.to_owned(),
            None => first_free_drive().ok_or_else(|| Error::unsupported("no free drive letter"))?,
        };
        let options = |info: &VolumeInfo, (total_bytes, free_bytes)| Options {
            fs_name: "APFS".into(),
            label: info.name.clone(),
            total_bytes,
            free_bytes,
            case_sensitive: info.case_sensitive,
        };
        let (view, live, info) = if write {
            let live = Arc::new(LiveVolume::open(container.clone(), volume, on_failure)?);
            let info = live.info().clone();
            (View::writable(live.clone(), options(&info, live.space()?)), Some(live), info)
        } else {
            let volume = container.open_volume(volume)?;
            let info = volume.info().clone();
            let options = options(&info, volume.space()?);
            (View::new(Arc::new(volume), options), None, info)
        };
        Ok(Self { mount: Mount::new(view, &drive)?, live, info })
    }

    pub fn is_writable(&self) -> bool {
        self.live.is_some()
    }

    /// Saves everything and holds back further use; see [`LiveVolume::pause`].
    pub fn pause(&self) -> Result<()> {
        let Some(live) = &self.live else { return Ok(()) };
        self.mount.flush();
        live.pause()
    }

    pub fn resume(&self) {
        if let Some(live) = &self.live {
            live.resume();
        }
    }

    /// Closes the drive and makes sure that everything is saved.
    pub fn close(self) -> Result<()> {
        self.resume();
        drop(self.mount);
        self.live.map_or(Ok(()), |live| live.sync())
    }
}

pub fn run(target: &Target, drive: Option<String>, write: bool) -> Result<()> {
    let dev = if write {
        open_for_writing(target)?
    } else if target.source.disk.to_string_lossy().to_ascii_lowercase().starts_with(r"\\.\physicaldrive") {
        // No other apfs program may change the disk while its drive is open.
        FileDevice::open_disk(&target.source.disk, false)?
    } else {
        FileDevice::open(&target.source.disk)?
    };
    let (container, volume) = choose(&target.source, Arc::new(dev))?;
    // Installed first, so that Ctrl+C can never skip closing the drive below.
    on_ctrl_c()?;
    let opened = Opened::new(&container, volume, drive.as_deref(), write, |e| {
        eprintln!("apfs: writing failed: {e}\nThe last changes are lost, and no more are accepted. Close the drive with Ctrl+C.");
    })?;
    drop(container);
    let access = if write { "reading and writing, EXPERIMENTAL" } else { "reading only" };
    println!("{} is open at {} for {access}.", opened.info.name.escape_debug(), opened.mount.drive());
    println!("Press Ctrl+C to close it before you unplug the disk.");
    if !opened.mount.visible_to_all {
        println!("Note: without Administrator rights the drive is visible only in this session.");
    }
    println!("\nThis program uses {WINFSP_NOTICE}");

    wait_for_ctrl_c();
    opened.close()?;
    println!("Closed. The disk can be unplugged.");
    Ok(())
}

pub fn on_ctrl_c() -> Result<()> {
    // SAFETY: `on_stop` has the required signature and lives for the whole program.
    if unsafe { SetConsoleCtrlHandler(Some(on_stop), 1) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn wait_for_ctrl_c() {
    let mut stop = STOP.0.lock().unwrap();
    while !*stop {
        stop = STOP.1.wait(stop).unwrap();
    }
}

static STOP: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Runs on its own thread for Ctrl+C, closing the window, logging off and shutdown.
unsafe extern "system" fn on_stop(_event: u32) -> i32 {
    if let Ok(mut stop) = STOP.0.lock() {
        *stop = true;
        STOP.1.notify_all();
    }
    // Windows ends the process when this returns, so leave time to unmount.
    thread::sleep(Duration::from_secs(5));
    1
}

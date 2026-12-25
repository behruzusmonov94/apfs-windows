//! Windows-only commands: finding disks and opening a volume as a drive.

use std::{
    io::{self, Write},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

use apfs_core::{find_containers, LiveVolume};
use vfs_core::{Error, FileDevice, Result, WritableFileSystem};
use vfs_mount::{
    first_free_drive,
    view::{Options, View},
    Mount, WINFSP_NOTICE,
};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

use crate::{change::open_for_writing, choose, open_volume, Target};

pub fn disks(out: &mut dyn Write) -> Result<()> {
    let mut found = false;
    for n in 0..64 {
        let path = format!(r"\\.\PhysicalDrive{n}");
        let device = match FileDevice::open(&path) {
            Ok(device) => device,
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied => {
                return Err(Error::unsupported("reading disks needs Administrator rights; use an elevated terminal"));
            }
            // No such disk, or a card reader without a card.
            Err(_) => continue,
        };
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

pub fn run(target: &Target, drive: Option<String>, write: bool) -> Result<()> {
    let live = if write { Some(Arc::new(open_live(target)?)) } else { None };
    let volume = if write { None } else { Some(open_volume(&target.source)?) };
    let drive = match drive {
        Some(d) => d,
        None => first_free_drive().ok_or_else(|| Error::unsupported("no free drive letter"))?,
    };
    let info = live.as_ref().map(|v| v.info()).or(volume.as_ref().map(|v| v.info())).unwrap().clone();
    let (total_bytes, free_bytes) = volume.as_ref().map_or(Ok((0, 0)), |v| v.space())?;
    let options = Options {
        fs_name: "APFS".into(),
        label: info.name.clone(),
        total_bytes,
        free_bytes,
        case_sensitive: info.case_sensitive,
    };
    // Installed first, so that Ctrl+C can never skip the unmount below.
    // SAFETY: `on_stop` has the required signature and lives for the whole program.
    if unsafe { SetConsoleCtrlHandler(Some(on_stop), 1) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let (view, access) = match (&live, volume) {
        (Some(live), _) => (View::writable(live.clone(), options), "reading and writing, EXPERIMENTAL"),
        (None, Some(volume)) => (View::new(Arc::new(volume), options), "reading only"),
        (None, None) => unreachable!(),
    };
    let mount = Mount::new(view, &drive)?;
    println!("{} is open at {} for {access}.", info.name.escape_debug(), mount.drive());
    println!("Press Ctrl+C to close it before you unplug the disk.");
    if !mount.visible_to_all {
        println!("Note: without Administrator rights the drive is visible only in this session.");
    }
    println!("\nThis program uses {WINFSP_NOTICE}");

    let mut stop = STOP.0.lock().unwrap();
    while !*stop {
        stop = STOP.1.wait(stop).unwrap();
    }
    drop(mount);
    if let Some(live) = live {
        live.sync()?;
    }
    println!("Closed. The disk can be unplugged.");
    Ok(())
}

fn open_live(target: &Target) -> Result<LiveVolume> {
    let dev = Arc::new(open_for_writing(target)?);
    let (container, volume) = choose(&target.source, dev)?;
    LiveVolume::open(container, volume, |e| {
        eprintln!("apfs: writing failed: {e}\nThe last changes are lost, and no more are accepted. Close the drive with Ctrl+C.");
    })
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

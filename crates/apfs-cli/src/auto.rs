//! `apfs auto`: a Windows service that opens APFS disks as drives by itself.

use std::{
    env, fs,
    fs::File,
    io::{self, Write},
    os::windows::io::{AsRawHandle, IntoRawHandle},
    path::{Path, PathBuf},
    ptr,
    sync::{
        atomic::{AtomicPtr, Ordering},
        mpsc::{channel, Sender},
        OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use clap::Subcommand;
use vfs_core::{Error, Result};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
        ERROR_SERVICE_DOES_NOT_EXIST, NO_ERROR,
    },
    System::{
        Console::{SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE},
        Services::*,
    },
};

use crate::{
    mount,
    watch::{self, log, Event},
};

const NAME: &str = apfs_status::SERVICE;
const TITLE: &str = "APFS disks";
const DESCRIPTION: &str = "Opens APFS disks as drives when they are plugged in.";
/// Tells the service to read its settings again. Services may define codes from 128 on.
const SETTINGS_CHANGED: u32 = 128;

#[derive(Subcommand)]
pub enum Auto {
    /// Install and start it. Disks open for reading only, except as allowed by `write`
    On,
    /// Stop and remove it
    Off,
    /// Show whether it runs, what it may change and what it did last
    Status,
    /// Let a volume be changed too (EXPERIMENTAL: a bug could destroy everything on it)
    Write {
        /// Name or id of a volume on a connected disk
        volume: String,
    },
    /// Take back `write` for a volume
    ReadOnly { volume: String },
    /// What Windows starts. In a terminal, it runs until Ctrl+C
    #[command(hide = true)]
    Run,
}

/// Where the program and its settings are installed. Only administrators may
/// write there, which matters for a program that runs with all rights.
pub struct Settings {
    dir: PathBuf,
}

impl Settings {
    fn installed() -> Result<Self> {
        let dir = apfs_status::folder().ok_or_else(|| Error::unsupported("no ProgramFiles directory"))?;
        Ok(Self { dir })
    }

    fn program(&self) -> PathBuf {
        self.dir.join("apfs.exe")
    }

    fn log(&self) -> PathBuf {
        self.dir.join("log.txt")
    }

    fn list(&self) -> PathBuf {
        self.dir.join("writable.txt")
    }

    /// Tells the tray icon what there is. None: the service does not run.
    pub fn publish(&self, text: Option<&str>) -> io::Result<()> {
        let file = self.dir.join(apfs_status::FILE);
        let Some(text) = text else { return fs::remove_file(file) };
        let new = self.dir.join("state.new");
        fs::write(&new, text)?;
        fs::rename(new, file)
    }

    /// Volumes that may be changed: id and the name at the time.
    fn writable(&self) -> Vec<(String, String)> {
        let text = fs::read_to_string(self.list()).unwrap_or_default();
        let line = |l: &str| l.split_once(' ').map(|(id, name)| (id.to_owned(), name.to_owned()));
        text.lines().filter_map(line).collect()
    }

    pub fn may_write(&self, uuid: &[u8; 16]) -> bool {
        let id = format_id(uuid);
        self.writable().iter().any(|(i, _)| *i == id)
    }

    fn save(&self, volumes: &[(String, String)]) -> Result<()> {
        let text: String = volumes.iter().map(|(id, name)| format!("{id} {name}\r\n")).collect();
        let new = self.dir.join("writable.new");
        fs::write(&new, text)?;
        Ok(fs::rename(new, self.list())?)
    }
}

pub fn format_id(uuid: &[u8; 16]) -> String {
    uuid.iter().map(|b| format!("{b:02X}")).collect()
}

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_ref().encode_wide().chain([0]).collect()
}

pub fn run(action: Auto, out: &mut dyn Write) -> Result<()> {
    match action {
        Auto::On => on(out),
        Auto::Off => off(out),
        Auto::Status => status(out),
        Auto::Write { volume } => allow(&volume, out),
        Auto::ReadOnly { volume } => forbid(&volume, out),
        Auto::Run => serve(),
    }
}

// ---- Commands ----

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: opened by the functions below.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn last_error() -> Error {
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
        return Error::unsupported("this needs Administrator rights; use an elevated terminal");
    }
    e.into()
}

fn check(ok: i32) -> Result<()> {
    if ok != 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

fn manager(access: u32) -> Result<Handle> {
    // SAFETY: null means this computer and the default database.
    let h = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) };
    if h.is_null() {
        Err(last_error())
    } else {
        Ok(Handle(h))
    }
}

/// None if it is not installed.
fn service(manager: &Handle, access: u32) -> Result<Option<Handle>> {
    // SAFETY: a valid manager handle and a NUL-terminated name.
    let h = unsafe { OpenServiceW(manager.0, wide(NAME).as_ptr(), access) };
    if !h.is_null() {
        return Ok(Some(Handle(h)));
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(e) if e == ERROR_SERVICE_DOES_NOT_EXIST as i32 => Ok(None),
        _ => Err(last_error()),
    }
}

fn state(service: &Handle) -> Result<SERVICE_STATUS_CURRENT_STATE> {
    // SAFETY: SERVICE_STATUS is plain data that the call fills in.
    unsafe {
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        check(QueryServiceStatus(service.0, &mut status))?;
        Ok(status.dwCurrentState)
    }
}

fn wait_for(service: &Handle, wanted: SERVICE_STATUS_CURRENT_STATE) -> Result<()> {
    let start = Instant::now();
    while state(service)? != wanted {
        if start.elapsed() > Duration::from_secs(60) {
            return Err(Error::unsupported("the service does not react; see `apfs auto status`"));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn control(service: &Handle, code: u32) -> Result<()> {
    // SAFETY: as in `state`.
    unsafe {
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        check(ControlService(service.0, code, &mut status))
    }
}

fn stop(service: &Handle) -> Result<()> {
    if state(service)? != SERVICE_STOPPED {
        control(service, SERVICE_CONTROL_STOP)?;
        wait_for(service, SERVICE_STOPPED)?;
    }
    Ok(())
}

/// The program file stays locked for a moment after the service stopped.
fn patiently(mut run: impl FnMut() -> io::Result<()>) -> Result<()> {
    for _ in 0..50 {
        if run().is_ok() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(run()?)
}

fn on(out: &mut dyn Write) -> Result<()> {
    vfs_mount::check_installed()?;
    let manager = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let existing = service(&manager, SERVICE_ALL_ACCESS)?;
    if let Some(s) = &existing {
        stop(s)?;
    }
    let settings = Settings::installed()?;
    fs::create_dir_all(&settings.dir)?;
    let (this, program) = (env::current_exe()?, settings.program());
    if fs::canonicalize(&this)? != fs::canonicalize(&program).unwrap_or_default() {
        patiently(|| fs::copy(&this, &program).map(drop))?;
    }
    let service = match existing {
        Some(s) => s,
        None => {
            let command = format!("\"{}\" auto run", program.display());
            // SAFETY: all strings are NUL-terminated and outlive the call.
            let h = unsafe {
                CreateServiceW(
                    manager.0,
                    wide(NAME).as_ptr(),
                    wide(TITLE).as_ptr(),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    wide(command).as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                )
            };
            if h.is_null() {
                return Err(last_error());
            }
            Handle(h)
        }
    };
    let mut description = wide(DESCRIPTION);
    let mut restart = [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 }; 2];
    // SAFETY: the structures and what they point to outlive the calls.
    unsafe {
        let info = SERVICE_DESCRIPTIONW { lpDescription: description.as_mut_ptr() };
        check(ChangeServiceConfig2W(service.0, SERVICE_CONFIG_DESCRIPTION, (&raw const info).cast()))?;
        let info = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 3600,
            lpRebootMsg: ptr::null_mut(),
            lpCommand: ptr::null_mut(),
            cActions: restart.len() as u32,
            lpsaActions: restart.as_mut_ptr(),
        };
        check(ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, (&raw const info).cast()))?;
        check(StartServiceW(service.0, 0, ptr::null()))?;
    }
    wait_for(&service, SERVICE_RUNNING)?;
    writeln!(out, "APFS disks now open by themselves when you plug them in, for reading only.")?;
    writeln!(out, "To allow changes on a volume too: apfs auto write NAME")?;
    writeln!(out, "Before unplugging a disk, use \"Safely Remove Hardware\" in the taskbar.")?;
    writeln!(out, "\nThis program uses {}", vfs_mount::WINFSP_NOTICE)?;
    Ok(())
}

fn off(out: &mut dyn Write) -> Result<()> {
    let manager = manager(SC_MANAGER_CONNECT)?;
    match service(&manager, SERVICE_ALL_ACCESS)? {
        Some(s) => {
            stop(&s)?;
            // SAFETY: a valid handle with full access.
            check(unsafe { DeleteService(s.0) })?;
        }
        None => writeln!(out, "It was not installed.")?,
    }
    let settings = Settings::installed()?;
    let program = settings.program();
    if program.exists() && fs::canonicalize(env::current_exe()?)? != fs::canonicalize(&program)? {
        patiently(|| fs::remove_file(&program))?;
    }
    writeln!(out, "APFS disks no longer open by themselves.")?;
    Ok(())
}

fn status(out: &mut dyn Write) -> Result<()> {
    let state = match service(&manager(SC_MANAGER_CONNECT)?, SERVICE_QUERY_STATUS)? {
        None => "off (turn it on with `apfs auto on`)",
        Some(s) if state(&s)? == SERVICE_RUNNING => "on",
        Some(_) => "installed, but not running",
    };
    writeln!(out, "Opening APFS disks by itself: {state}")?;
    let settings = Settings::installed()?;
    for (_, name) in settings.writable() {
        writeln!(out, "May be changed: {name}")?;
    }
    let text = fs::read(settings.log()).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<_> = text.lines().collect();
    if !lines.is_empty() {
        writeln!(out, "\nLast events:")?;
    }
    for line in &lines[lines.len().saturating_sub(15)..] {
        writeln!(out, "  {line}")?;
    }
    Ok(())
}

fn allow(wanted: &str, out: &mut dyn Write) -> Result<()> {
    let mut found = Vec::new();
    for (path, device) in mount::physical_drives() {
        let Ok(containers) = device.and_then(|d| apfs_core::find_containers(std::sync::Arc::new(d))) else { continue };
        for container in containers {
            let volumes = container.volumes()?;
            let alone = volumes.len() == 1;
            let same = volumes.into_iter().filter(|v| v.name == wanted || format_id(&v.uuid) == wanted);
            found.extend(same.map(|v| (path.clone(), v, alone)));
        }
    }
    let [(path, volume, alone)] = found.as_slice() else {
        return Err(Error::unsupported(match found.len() {
            0 => format!("no connected disk has a volume called {wanted:?}; see `apfs disks` (as Administrator)"),
            n => format!("{n} volumes are called {wanted:?}; connect only the disk you mean"),
        }));
    };
    if !alone {
        return Err(Error::unsupported("changing a disk with several volumes this way; use `apfs mount --write`"));
    }
    let settings = Settings::installed()?;
    if !settings.program().exists() {
        return Err(Error::unsupported("this before `apfs auto on`"));
    }
    let id = format_id(&volume.uuid);
    let mut volumes = settings.writable();
    volumes.retain(|(i, _)| *i != id);
    volumes.push((id, volume.name.escape_debug().to_string()));
    settings.save(&volumes)?;
    notify()?;
    writeln!(out, "{} on {path} may now be changed. This is EXPERIMENTAL:", volume.name.escape_debug())?;
    writeln!(out, "keep a copy of everything on it that you need.")?;
    Ok(())
}

fn forbid(wanted: &str, out: &mut dyn Write) -> Result<()> {
    let settings = Settings::installed()?;
    let mut volumes = settings.writable();
    let before = volumes.len();
    volumes.retain(|(id, name)| name != wanted && *name != wanted.escape_debug().to_string() && id != wanted);
    if volumes.len() == before {
        return Err(Error::unsupported(format!("{wanted:?} is not in the list; see `apfs auto status`")));
    }
    settings.save(&volumes)?;
    notify()?;
    writeln!(out, "{} is opened only for reading from now on.", wanted.escape_debug())?;
    Ok(())
}

/// Has a running service use the new settings.
fn notify() -> Result<()> {
    if let Some(s) = service(&manager(SC_MANAGER_CONNECT)?, SERVICE_ALL_ACCESS)? {
        if state(&s)? == SERVICE_RUNNING {
            control(&s, SETTINGS_CHANGED)?;
        }
    }
    Ok(())
}

// ---- The service itself ----

static EVENTS: OnceLock<Sender<Event>> = OnceLock::new();
static STATUS: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(ptr::null_mut());

fn serve() -> Result<()> {
    let mut name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: ptr::null_mut(), lpServiceProc: None },
    ];
    // SAFETY: the table ends with an empty entry and outlives the call, which
    // returns when the service has stopped.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT as i32) {
        return Err(error.into());
    }
    // Started in a terminal.
    let (events, received) = channel();
    let stop = events.clone();
    mount::on_ctrl_c()?;
    thread::spawn(move || {
        mount::wait_for_ctrl_c();
        let _ = stop.send(Event::Stop);
    });
    watch::run(Settings::installed()?, events, received)
}

unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
    let handle = RegisterServiceCtrlHandlerExW(wide(NAME).as_ptr(), Some(on_control), ptr::null());
    if handle.is_null() {
        return;
    }
    STATUS.store(handle, Ordering::SeqCst);
    let (events, received) = channel();
    let _ = EVENTS.set(events.clone());
    let result = Settings::installed().and_then(|settings| {
        log_to(&settings.log())?;
        log("started");
        report(SERVICE_RUNNING, 0);
        watch::run(settings, events, received)
    });
    match &result {
        Ok(()) => log("stopped"),
        Err(e) => log(&format!("stopped: {e}")),
    }
    report(SERVICE_STOPPED, result.is_err() as u32);
}

unsafe extern "system" fn on_control(code: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
    let event = match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_PRESHUTDOWN => {
            report(SERVICE_STOP_PENDING, 0);
            Event::Stop
        }
        SETTINGS_CHANGED => Event::SettingsChanged,
        SERVICE_CONTROL_INTERROGATE => return NO_ERROR,
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    };
    if let Some(events) = EVENTS.get() {
        let _ = events.send(event);
    }
    NO_ERROR
}

fn report(state: SERVICE_STATUS_CURRENT_STATE, error: u32) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN } else { 0 },
        dwWin32ExitCode: error,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_STOP_PENDING { 60_000 } else { 0 },
    };
    // SAFETY: the handle comes from RegisterServiceCtrlHandlerExW.
    unsafe { SetServiceStatus(STATUS.load(Ordering::SeqCst), &status) };
}

/// Sends everything this process prints to a file, which starts over when it gets long.
fn log_to(path: &Path) -> Result<()> {
    let long = fs::metadata(path).is_ok_and(|m| m.len() > 1 << 20);
    let mut options = File::options();
    let file = if long { options.write(true).truncate(true) } else { options.append(true).create(true) }.open(path)?;
    // SAFETY: the handle stays open for the rest of the process.
    unsafe {
        SetStdHandle(STD_OUTPUT_HANDLE, file.as_raw_handle());
        SetStdHandle(STD_ERROR_HANDLE, file.as_raw_handle());
    }
    let _ = file.into_raw_handle();
    Ok(())
}

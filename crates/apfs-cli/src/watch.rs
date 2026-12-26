//! Opens APFS disks as drives when they are plugged in, and closes them before
//! they are unplugged. Windows only; see `auto` for the service around it.

use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    fs::File,
    io,
    os::windows::io::AsRawHandle,
    ptr,
    sync::{
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc, Weak,
    },
    thread,
    time::{Duration, Instant},
};

use apfs_core::{find_containers, Container, VolumeInfo};
use apfs_status::{to_text, Access, Problem, Volume};
use vfs_core::{BlockDevice, Error, FileDevice, Result};
use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::{
        CM_Register_Notification, CM_Unregister_Notification, CM_NOTIFY_ACTION,
        CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL, CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL,
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED,
        CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_0,
        CM_NOTIFY_FILTER_0_0, CM_NOTIFY_FILTER_0_2, CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
        CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CR_SUCCESS, HCMNOTIFICATION,
    },
    Foundation::{ERROR_CANCELLED, ERROR_SUCCESS, HANDLE, SYSTEMTIME},
    System::{
        Ioctl::GUID_DEVINTERFACE_DISK,
        Power::{
            PowerRegisterSuspendResumeNotification, PowerUnregisterSuspendResumeNotification,
            DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
        },
        SystemInformation::GetLocalTime,
    },
    UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND},
};

use crate::{
    auto::{format_id, Settings},
    mount,
};

pub enum Event {
    DiskArrived,
    DiskLeft,
    SettingsChanged,
    /// Windows wants to remove the disk and waits for the answer.
    Leaving {
        path: String,
        closed: Sender<()>,
    },
    /// Another program did not let the disk go.
    Stayed(String),
    Gone(String),
    Failed {
        path: String,
        instance: u64,
        error: Error,
    },
    Sleep {
        saved: Sender<()>,
    },
    Wake,
    Stop,
}

/// How long Windows is kept waiting while files are saved.
const PATIENCE: Duration = Duration::from_secs(20);

pub fn log(text: &str) {
    // SAFETY: SYSTEMTIME is plain data that the call fills in.
    let t = unsafe {
        let mut t: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    println!("{}-{:02}-{:02} {:02}:{:02}:{:02}  {text}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
}

struct Disk {
    instance: u64,
    /// How often in a row it did not answer.
    failures: u32,
    volumes: Vec<mount::Opened>,
    /// What the tray icon shows.
    listed: Vec<Volume>,
    device: Weak<dyn BlockDevice>,
    /// Transactions of the containers when they were opened.
    transactions: Vec<u64>,
    /// Which volumes the settings allowed to change.
    allowed: HashSet<[u8; 16]>,
    notification: Notification,
}

struct Watcher {
    settings: Settings,
    events: Sender<Event>,
    disks: HashMap<String, Disk>,
    /// Volumes on disks that could not be opened.
    unopened: Vec<Volume>,
    /// What the tray icon was told last.
    published: Option<String>,
    /// Closed because Windows is about to remove them. They must not be opened again meanwhile.
    leaving: HashMap<String, (Instant, Notification)>,
    /// Disks where writing failed; read-only until they are plugged in again.
    distrusted: HashSet<String>,
    /// The last message about each disk, to say everything once.
    said: HashMap<String, String>,
    /// When to look for disks again.
    looks: Vec<Instant>,
    /// Read-only disks still have to be compared with what is known since waking up.
    compare: bool,
    next_instance: u64,
}

/// Runs until [`Event::Stop`].
pub fn run(settings: Settings, events: Sender<Event>, received: Receiver<Event>) -> Result<()> {
    let _disks = Notification::for_new_disks(events.clone())?;
    let _power = PowerNotification::new(events.clone())?;
    let mut w = Watcher {
        settings,
        events,
        disks: HashMap::new(),
        unopened: Vec::new(),
        published: None,
        leaving: HashMap::new(),
        distrusted: HashSet::new(),
        said: HashMap::new(),
        looks: Vec::new(),
        compare: false,
        next_instance: 0,
    };
    w.look_soon();
    loop {
        w.publish();
        let next = w.looks.iter().min().copied();
        let wait = next.map_or(Duration::from_secs(3600), |t| t.saturating_duration_since(Instant::now()));
        match received.recv_timeout(wait) {
            Ok(Event::Stop) => break,
            Ok(event) => w.handle(event),
            Err(RecvTimeoutError::Timeout) => {
                w.looks.retain(|&t| t > Instant::now());
                w.look();
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // Lets callbacks that wait for an answer go on; unregistering waits for them.
    drop(received);
    for (path, disk) in w.disks.drain() {
        close(&path, disk);
    }
    let _ = w.settings.publish(None);
    Ok(())
}

/// How a volume is shown when it is not open.
fn list(path: &str, info: &VolumeInfo, problem: Problem) -> Volume {
    Volume {
        id: format_id(&info.uuid),
        name: info.name.clone(),
        disk: path.into(),
        drive: String::new(),
        access: Access::None,
        problem: Some(match info {
            v if v.encrypted => Problem::Encrypted,
            v if v.sealed => Problem::Unsupported,
            _ => problem,
        }),
    }
}

impl Watcher {
    /// Tells the tray icon what changed, if anything did.
    fn publish(&mut self) {
        let mut volumes: Vec<_> = self.disks.values().flat_map(|d| &d.listed).chain(&self.unopened).cloned().collect();
        volumes.sort_by(|a, b| (&a.disk, &a.name).cmp(&(&b.disk, &b.name)));
        let text = to_text(&volumes);
        if self.published.as_ref() == Some(&text) {
            return;
        }
        // The icon may be reading the file just now.
        for _ in 0..10 {
            match self.settings.publish(Some(&text)) {
                Ok(()) => {
                    self.published = Some(text);
                    return;
                }
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
        // Try again after the next event.
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::DiskArrived => {
                log("a disk was plugged in");
                // It may be one that just left, and Windows does not always say that
                // the removal is complete. A disk still on its way out keeps a moment.
                self.leaving.retain(|_, (since, _)| since.elapsed() < Duration::from_secs(1));
                self.look_soon();
            }
            Event::DiskLeft => self.look_soon(),
            Event::SettingsChanged => {
                self.distrusted.clear();
                self.said.clear();
                let settings = &self.settings;
                let outdated = |d: &Disk| {
                    d.volumes.iter().any(|v| settings.may_write(&v.info.uuid) != d.allowed.contains(&v.info.uuid))
                };
                let paths: Vec<_> = self.disks.iter().filter(|(_, d)| outdated(d)).map(|(p, _)| p.clone()).collect();
                paths.iter().for_each(|p| self.close(p));
                self.look_soon();
            }
            Event::Leaving { path, closed } => {
                log(&format!("{path}: Windows wants to remove it"));
                if let Some(disk) = self.disks.remove(&path) {
                    let notification = close(&path, disk);
                    self.leaving.insert(path, (Instant::now(), notification));
                }
                let _ = closed.send(());
                // In case it stays after all and nobody says so.
                self.look_soon();
            }
            Event::Stayed(path) => {
                log(&format!("{path}: stays, another program is using it"));
                self.leaving.remove(&path);
                self.look_soon();
            }
            Event::Gone(path) => {
                self.leaving.remove(&path);
                self.close(&path);
                self.distrusted.remove(&path);
                self.said.remove(&path);
                self.look_soon();
            }
            Event::Failed { path, instance, error } => {
                if self.disks.get(&path).is_none_or(|d| d.instance != instance) {
                    return;
                }
                log(&format!("{path}: {error}"));
                self.close(&path);
                if !matches!(&error, Error::Io(e) if e.kind() == io::ErrorKind::StaleNetworkFileHandle) {
                    self.distrusted.insert(path);
                }
                self.look_soon();
            }
            Event::Sleep { saved } => {
                for volume in self.disks.values().flat_map(|d| &d.volumes) {
                    if let Err(e) = volume.pause() {
                        log(&format!("{}: {e}", volume.info.name.escape_debug()));
                    }
                }
                let _ = saved.send(());
            }
            Event::Wake => {
                self.disks.values().flat_map(|d| &d.volumes).for_each(|v| v.resume());
                self.compare = true;
                self.look_soon();
            }
            Event::Stop => {}
        }
    }

    /// Looks at once and again a little later, since new disks take a moment.
    fn look_soon(&mut self) {
        let now = Instant::now();
        self.looks = [0, 1, 3, 8, 15, 25, 40].map(|s| now + Duration::from_secs(s)).to_vec();
    }

    fn close(&mut self, path: &str) {
        if let Some(disk) = self.disks.remove(path) {
            close(path, disk);
        }
    }

    fn say(&mut self, path: &str, text: String) {
        if self.said.get(path) != Some(&text) {
            log(&format!("{path}: {text}"));
            self.said.insert(path.into(), text);
        }
    }

    fn look(&mut self) {
        if std::mem::take(&mut self.compare) {
            self.compare_read_only();
        }
        self.leaving.retain(|_, (since, _)| since.elapsed() < PATIENCE);
        self.close_vanished();
        self.unopened.clear();
        let mut present = HashSet::new();
        for (path, device) in mount::physical_drives() {
            // One that was just unplugged may still be there but not answer.
            if self.disks.contains_key(&path) || device.as_ref().is_ok_and(|d| d.read_at(&mut [0; 4096], 0).is_ok()) {
                present.insert(path.clone());
            }
            if self.disks.contains_key(&path) || self.leaving.contains_key(&path) {
                continue;
            }
            let found = match device.and_then(|d| find_containers(Arc::new(d))) {
                // Many disks have nothing to do with APFS.
                Ok(found) if found.is_empty() => continue,
                Ok(found) => found,
                Err(e) => {
                    self.say(&path, e.to_string());
                    continue;
                }
            };
            let shown = found.iter().filter_map(|c| c.volumes().ok()).flatten().filter(|v| !v.hidden);
            let unopened: Vec<_> = shown.map(|v| list(&path, &v, Problem::Error)).collect();
            match self.open(&path, found) {
                Ok(Some(disk)) => {
                    self.said.remove(&path);
                    self.disks.insert(path, disk);
                }
                Ok(None) => self.unopened.extend(unopened),
                Err(e) => {
                    self.unopened.extend(unopened);
                    self.say(&path, format!("could not open it: {e}"));
                }
            }
        }
        // Writing also fails because of unplugging. That says nothing about the disk.
        self.distrusted.retain(|path| present.contains(path));
    }

    fn open(&mut self, path: &str, found: Vec<Container>) -> Result<Option<Disk>> {
        let mut allowed = HashSet::new();
        let mut write = false;
        let mut any = false;
        for container in &found {
            let volumes = container.volumes()?;
            for v in &volumes {
                any |= !v.hidden && !v.encrypted && !v.sealed;
                if self.settings.may_write(&v.uuid) {
                    allowed.insert(v.uuid);
                    // Two writers in one container would destroy each other's changes.
                    write |= volumes.len() == 1 && !self.distrusted.contains(path);
                }
            }
        }
        if !any {
            self.say(path, "no volume that this program can open (encrypted ones are not supported yet)".into());
            return Ok(None);
        }
        drop(found);

        self.next_instance += 1;
        let instance = self.next_instance;
        // Registered first, so that no removal can be missed.
        let notification = Notification::for_disk(path, self.events.clone())?;
        let device: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_disk(path, write)?);
        let mut disk = Disk {
            instance,
            failures: 0,
            volumes: Vec::new(),
            listed: Vec::new(),
            device: Arc::downgrade(&device),
            transactions: Vec::new(),
            allowed,
            notification,
        };
        for container in find_containers(device)? {
            let container = Arc::new(container);
            disk.transactions.push(container.transaction());
            let volumes = container.volumes()?;
            let alone = volumes.len() == 1;
            for info in volumes.into_iter().filter(|v| !v.hidden) {
                if info.encrypted || info.sealed {
                    disk.listed.push(list(path, &info, Problem::Unsupported));
                    continue;
                }
                let mut problem = if !alone {
                    Some(Problem::Several)
                } else {
                    self.distrusted.contains(path).then_some(Problem::Failed)
                };
                let name = info.name.escape_debug().to_string();
                let mut wanted = write && alone && disk.allowed.contains(&info.uuid);
                if disk.allowed.contains(&info.uuid) && !wanted {
                    let why = if alone { "writing failed before" } else { "the disk has several volumes" };
                    log(&format!("{name}: only for reading, because {why}"));
                }
                let result = loop {
                    let (events, path) = (self.events.clone(), path.to_owned());
                    let failed = move |error| {
                        let _ = events.send(Event::Failed { path, instance, error });
                    };
                    match mount::Opened::new(&container, info.index, None, wanted, failed) {
                        // Such as snapshots; reading may still work.
                        Err(e @ Error::Unsupported(_)) if wanted => {
                            log(&format!("{name}: only for reading, because of: {e}"));
                            wanted = false;
                            problem = Some(Problem::Unsupported);
                        }
                        other => break other,
                    }
                };
                match result {
                    Ok(v) => {
                        let access = if wanted { "reading and writing" } else { "reading" };
                        log(&format!("{name}: opened at {} for {access}", v.mount.drive()));
                        disk.listed.push(Volume {
                            drive: v.mount.drive().into(),
                            access: if wanted { Access::Write } else { Access::Read },
                            problem,
                            ..list(path, &info, Problem::Error)
                        });
                        disk.volumes.push(v);
                    }
                    Err(e) => {
                        disk.listed.push(list(path, &info, Problem::Error));
                        log(&format!("{name}: {e}"));
                    }
                }
            }
        }
        if disk.volumes.is_empty() {
            return Err(Error::unsupported("no volume could be opened"));
        }
        Ok(Some(disk))
    }

    /// Closes disks that no longer answer, in case Windows did not say that they are
    /// gone. One failure is not enough: a disk may need a moment after sleeping.
    fn close_vanished(&mut self) {
        let mut vanished = Vec::new();
        for (path, disk) in &mut self.disks {
            let answers = disk.device.upgrade().is_some_and(|d| d.read_at(&mut [0; 4096], 0).is_ok());
            disk.failures = if answers { 0 } else { disk.failures + 1 };
            if disk.failures >= 3 {
                vanished.push(path.clone());
            }
        }
        for path in vanished {
            log(&format!("{path}: does not answer any more"));
            self.close(&path);
        }
    }

    /// Reopens read-only disks that another computer changed while this one slept.
    fn compare_read_only(&mut self) {
        let mut outdated = Vec::new();
        for (path, disk) in self.disks.iter().filter(|(_, d)| d.volumes.iter().all(|v| !v.is_writable())) {
            let Some(device) = disk.device.upgrade() else { continue };
            match find_containers(device) {
                Ok(now) if now.iter().map(|c| c.transaction()).eq(disk.transactions.iter().copied()) => {}
                Ok(_) => outdated.push(path.clone()),
                // Perhaps not ready yet; look again next time.
                Err(_) => self.compare = true,
            }
        }
        for path in outdated {
            log(&format!("{path}: changed by another computer, opening it again"));
            self.close(&path);
        }
    }
}

/// Saves and closes all volumes of a disk, and waits until Windows can have it.
fn close(path: &str, disk: Disk) -> Notification {
    let Disk { volumes, device, notification, .. } = disk;
    for volume in volumes {
        let (name, drive) = (volume.info.name.escape_debug().to_string(), volume.mount.drive().to_owned());
        match volume.close() {
            Ok(()) => log(&format!("{name}: closed {drive}")),
            Err(e) => log(&format!("{name}: closed {drive}, but the last changes were not saved: {e}")),
        }
    }
    let start = Instant::now();
    while device.strong_count() > 0 && start.elapsed() < PATIENCE / 2 {
        thread::sleep(Duration::from_millis(20));
    }
    if device.strong_count() > 0 {
        log(&format!("{path}: still in use"));
    }
    notification
}

struct Context {
    /// None for the notification about all new disks.
    path: Option<String>,
    events: Sender<Event>,
}

/// A registration for events of one disk or about new disks.
struct Notification {
    handle: HCMNOTIFICATION,
    // Used by the callback until the registration ends.
    _context: Box<Context>,
}

impl Notification {
    fn for_new_disks(events: Sender<Event>) -> Result<Self> {
        let class = CM_NOTIFY_FILTER_0 { DeviceInterface: CM_NOTIFY_FILTER_0_2 { ClassGuid: GUID_DEVINTERFACE_DISK } };
        Self::new(CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, class, Context { path: None, events })
    }

    fn for_disk(path: &str, events: Sender<Event>) -> Result<Self> {
        // Only needed to say which disk is meant. An open handle would keep it from being removed.
        let disk = File::open(path)?;
        let target = CM_NOTIFY_FILTER_0 { DeviceHandle: CM_NOTIFY_FILTER_0_0 { hTarget: disk.as_raw_handle() } };
        Self::new(CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, target, Context { path: Some(path.into()), events })
    }

    fn new(kind: i32, target: CM_NOTIFY_FILTER_0, context: Context) -> Result<Self> {
        let filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            Flags: 0,
            FilterType: kind,
            Reserved: 0,
            u: target,
        };
        let context = Box::new(context);
        let mut handle = ptr::null_mut();
        // SAFETY: the context is boxed and outlives the registration.
        let result =
            unsafe { CM_Register_Notification(&filter, (&raw const *context).cast(), Some(on_device), &mut handle) };
        if result != CR_SUCCESS {
            return Err(io::Error::other(format!("could not watch for disks (error {result})")).into());
        }
        Ok(Self { handle, _context: context })
    }
}

impl Drop for Notification {
    fn drop(&mut self) {
        // SAFETY: registered in `new`. This waits for running callbacks.
        unsafe { CM_Unregister_Notification(self.handle) };
    }
}

unsafe extern "system" fn on_device(
    _: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    let context = &*context.cast::<Context>();
    let send = |event| {
        let _ = context.events.send(event);
    };
    match (&context.path, action) {
        (None, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL) => send(Event::DiskArrived),
        (None, CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL) => send(Event::DiskLeft),
        (Some(path), CM_NOTIFY_ACTION_DEVICEQUERYREMOVE) => {
            let (closed, wait) = channel();
            send(Event::Leaving { path: path.clone(), closed });
            if let Err(RecvTimeoutError::Timeout) = wait.recv_timeout(PATIENCE) {
                // Better to refuse than to lose what is not saved yet.
                return ERROR_CANCELLED;
            }
        }
        (Some(path), CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED) => send(Event::Stayed(path.clone())),
        (Some(path), CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE) => send(Event::Gone(path.clone())),
        _ => {}
    }
    ERROR_SUCCESS
}

struct PowerNotification {
    handle: *mut c_void,
    _context: Box<Sender<Event>>,
}

impl PowerNotification {
    fn new(events: Sender<Event>) -> Result<Self> {
        let context = Box::new(events);
        let mut parameters = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_power),
            Context: (&raw const *context).cast_mut().cast(),
        };
        let mut handle = ptr::null_mut();
        // SAFETY: with this flag the "recipient" is the structure above, which is
        // copied; the context is boxed and outlives the registration.
        let error = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                (&raw mut parameters).cast::<c_void>() as HANDLE,
                &mut handle,
            )
        };
        if error != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(error as i32).into());
        }
        Ok(Self { handle, _context: context })
    }
}

impl Drop for PowerNotification {
    fn drop(&mut self) {
        // SAFETY: registered in `new`.
        unsafe { PowerUnregisterSuspendResumeNotification(self.handle as _) };
    }
}

unsafe extern "system" fn on_power(context: *const c_void, event: u32, _: *const c_void) -> u32 {
    let events = &*context.cast::<Sender<Event>>();
    match event {
        PBT_APMSUSPEND => {
            let (saved, wait) = channel();
            let _ = events.send(Event::Sleep { saved });
            // Windows gives programs only a moment.
            let _ = wait.recv_timeout(Duration::from_secs(5));
        }
        PBT_APMRESUMEAUTOMATIC => {
            let _ = events.send(Event::Wake);
        }
        _ => {}
    }
    ERROR_SUCCESS
}

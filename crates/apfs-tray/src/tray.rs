//! The icon, its menu and its notifications.

use std::{cell::RefCell, env, ffi::OsString, fs, io, mem::zeroed, ptr, sync::OnceLock, thread};

use apfs_status::{Access, Problem, Volume};
use windows_sys::Win32::{
    Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM},
    System::{
        Com::{CoInitializeEx, COINIT_APARTMENTTHREADED},
        LibraryLoader::GetModuleHandleW,
        Threading::CreateMutexW,
    },
    UI::{
        Shell::{
            Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD,
            NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICONDATAW,
            NOTIFYICON_VERSION_4,
        },
        WindowsAndMessaging::*,
    },
};

use crate::{
    eject::eject,
    ui::{self, dialog, fill, icon, run_elevated, wide, Elevated},
    words::{Words, ALL},
};

const CLASS: &str = "ApfsTray";
const HOME: &str = "https://github.com/behruzusmonov94/apfs-windows";

/// Windows tells about clicks on the icon.
const ICON: u32 = WM_APP + 1;
/// Started again: show the menu.
const SHOW: u32 = WM_APP + 2;
/// A [`Done`] of a background thread.
const DONE: u32 = WM_APP + 3;

// Menu commands. Those of disks are `DISK + 10 * position + action`.
const TURN_ON: usize = 1;
const HELP: usize = 2;
const HIDE: usize = 3;
const LANGUAGE: usize = 10;
const DISK: usize = 100;
const OPEN: usize = 0;
const ACCESS: usize = 1;
const EJECT: usize = 2;

enum Done {
    Elevated(Elevated),
    Ejected { name: String, ok: bool },
}

struct Tray {
    window: HWND,
    words: &'static Words,
    /// Grey, for reading, for writing.
    icons: [HICON; 3],
    added: bool,
    running: bool,
    volumes: Vec<Volume>,
    /// What the menu shows, which commands refer to.
    shown: Vec<Volume>,
    menu_open: bool,
    /// Something runs in the background; commands wait.
    busy: bool,
    /// Drive to open when the notification is clicked.
    clicked: Option<String>,
}

thread_local! {
    // Never borrowed while a menu or dialog is open, since those handle messages too.
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

fn with<T>(f: impl FnOnce(&mut Tray) -> T) -> Option<T> {
    TRAY.with(|t| t.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn run() {
    let welcome = env::args().any(|a| a == "--welcome");
    // SAFETY: plain window code; all strings are NUL-terminated and outlive the calls.
    unsafe {
        let class = wide(CLASS);
        CreateMutexW(ptr::null(), 0, wide("ApfsTray").as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if !welcome {
                let other = FindWindowW(class.as_ptr(), ptr::null());
                let mut process = 0;
                GetWindowThreadProcessId(other, &mut process);
                AllowSetForegroundWindow(process);
                PostMessageW(other, SHOW, 0, 0);
            }
            return;
        }
        CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let module = GetModuleHandleW(ptr::null());
        let mut info: WNDCLASSW = zeroed();
        info.lpfnWndProc = Some(on_message);
        info.hInstance = module;
        info.lpszClassName = class.as_ptr();
        RegisterClassW(&info);
        // Explorer sends this to all windows when it starts again and forgot the icons.
        let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("APFS for Windows").as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            module,
            ptr::null(),
        );
        if window.is_null() {
            return;
        }
        let size = GetSystemMetrics(SM_CXSMICON);
        let files: [&[u8]; 3] = [
            include_bytes!("../icons/off.ico"),
            include_bytes!("../icons/read.ico"),
            include_bytes!("../icons/write.ico"),
        ];
        let code = ui::language();
        TRAY.set(Some(Tray {
            window,
            words: ALL.iter().find(|w| w.code == code).unwrap_or(&ALL[0]),
            icons: files.map(|f| icon(f, size)),
            added: false,
            running: false,
            volumes: Vec::new(),
            shown: Vec::new(),
            menu_open: false,
            busy: false,
            clicked: None,
        }));
        with(|t| {
            t.read();
            t.show();
            if welcome {
                t.notify(t.words.welcome, t.words.welcome_text, false);
            }
        });
        SetTimer(window, 1, 1000, None);
        let mut message = zeroed();
        while GetMessageW(&mut message, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

impl Tray {
    /// Reads what the service says. True if something changed.
    fn read(&mut self) -> bool {
        let running = ui::service_runs(apfs_status::SERVICE);
        let file = apfs_status::folder().unwrap_or_default().join(apfs_status::FILE);
        let volumes = match fs::read_to_string(file) {
            Ok(text) if running => apfs_status::parse(&text),
            // The service is writing it just now.
            Err(e) if running && e.kind() != io::ErrorKind::NotFound => self.volumes.clone(),
            _ => Vec::new(),
        };
        let changed = running != self.running || volumes != self.volumes;
        self.running = running;
        self.volumes = volumes;
        if !self.menu_open {
            self.shown = self.volumes.clone();
        }
        changed
    }

    fn data(&self, flags: u32) -> NOTIFYICONDATAW {
        // SAFETY: plain data for which zero is valid.
        let mut data: NOTIFYICONDATAW = unsafe { zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.window;
        data.uID = 1;
        data.uFlags = flags;
        data
    }

    fn describe(&self, v: &Volume) -> String {
        let w = self.words;
        let access = match (v.access, v.problem) {
            (Access::Write, _) => w.writing,
            (Access::Read, _) => w.reading,
            (_, Some(Problem::Encrypted)) => w.encrypted,
            _ => w.error,
        };
        let drive = if v.drive.is_empty() { String::new() } else { format!(" ({})", v.drive) };
        format!("{}{drive}: {access}", v.name)
    }

    /// Shows the current state in the icon.
    fn show(&mut self) {
        let mut data = self.data(NIF_ICON | NIF_TIP | NIF_SHOWTIP | NIF_MESSAGE);
        data.uCallbackMessage = ICON;
        data.hIcon = if self.volumes.iter().any(|v| v.access == Access::Write) {
            self.icons[2]
        } else if self.volumes.iter().any(|v| v.access == Access::Read) {
            self.icons[1]
        } else {
            self.icons[0]
        };
        let mut lines: Vec<_> = self.volumes.iter().map(|v| self.describe(v)).collect();
        if lines.is_empty() {
            lines = vec![if self.running { self.words.on } else { self.words.off }.into()];
            if self.running {
                lines.push(self.words.no_disks.into());
            }
        }
        fill(&mut data.szTip, &lines.join("\n"));
        // SAFETY: the structure is complete, with its size.
        unsafe {
            if self.added && Shell_NotifyIconW(NIM_MODIFY, &data) != 0 {
                return;
            }
            // Fails while the taskbar is not there yet; the timer tries again.
            self.added = Shell_NotifyIconW(NIM_ADD, &data) != 0;
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
    }

    fn notify(&mut self, title: &str, text: &str, warning: bool) {
        self.clicked = None;
        let mut data = self.data(NIF_INFO);
        fill(&mut data.szInfoTitle, title);
        fill(&mut data.szInfo, text);
        data.dwInfoFlags = if warning { NIIF_WARNING } else { NIIF_INFO };
        // SAFETY: as in `show`.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    fn update(&mut self) {
        let before = self.volumes.clone();
        if !self.read() {
            if !self.added {
                self.show();
            }
            return;
        }
        self.show();
        let w = self.words;
        for v in self.volumes.clone() {
            if before.contains(&v) {
                continue;
            }
            let title = |text: &str| text.replace("{drive}", &v.drive).replace("{}", &v.name);
            match (v.access, v.problem) {
                (_, Some(Problem::Failed)) => self.notify(&title(w.failed_title), w.failed, true),
                (_, Some(Problem::Encrypted)) => self.notify(&title(w.encrypted_title), w.encrypted, true),
                // May be over in a moment. The menu tells it.
                (Access::None, _) => {}
                (access, _) => {
                    let text = if access == Access::Write { w.opened_writing } else { w.opened_reading };
                    self.notify(&title(w.opened), text, false);
                    self.clicked = Some(v.drive.clone());
                }
            }
        }
    }

    /// Does something slow in the background, and then sends the result to the window.
    fn start(&mut self, work: impl FnOnce(usize) -> Done + Send + 'static) {
        self.busy = true;
        let window = self.window as usize;
        thread::spawn(move || {
            // SAFETY: the message carries ownership of the box to the window.
            unsafe {
                CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
                let done = Box::into_raw(Box::new(work(window)));
                if PostMessageW(window as HWND, DONE, 0, done as LPARAM) == 0 {
                    drop(Box::from_raw(done));
                }
            }
        });
    }

    /// Runs `apfs auto` as administrator.
    fn auto(&mut self, arguments: String) {
        let Some(folder) = apfs_status::folder() else { return };
        let program: OsString = folder.join("apfs.exe").into();
        self.start(move |window| Done::Elevated(run_elevated(window, &program, &format!("auto {arguments}"))));
    }

    fn menu(&self) -> HMENU {
        let w = self.words;
        // SAFETY: the menu is new, and the strings are copied.
        unsafe {
            let menu = CreatePopupMenu();
            let add = |menu: HMENU, flags: u32, id: usize, text: &str| {
                // A single & would underline the next letter.
                AppendMenuW(menu, MF_STRING | flags, id, wide(text.replace('&', "&&")).as_ptr());
            };
            let line = || AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            let idle = if self.busy { MF_GRAYED } else { 0 };
            add(menu, MF_GRAYED, 0, if self.running { w.on } else { w.off });
            if !self.running {
                add(menu, idle, TURN_ON, w.turn_on);
            } else if self.shown.is_empty() {
                line();
                add(menu, MF_GRAYED, 0, w.no_disks);
            }
            for (i, v) in self.shown.iter().enumerate() {
                let id = DISK + 10 * i;
                line();
                add(menu, MF_GRAYED, 0, &self.describe(v));
                if v.access != Access::None {
                    add(menu, 0, id + OPEN, w.open);
                    match v.problem {
                        Some(Problem::Several) => add(menu, MF_GRAYED, 0, w.several),
                        Some(Problem::Failed) => add(menu, MF_GRAYED, 0, w.failed),
                        Some(_) => add(menu, MF_GRAYED, 0, w.unsupported),
                        None => {
                            let mark = if v.access == Access::Write { MF_CHECKED } else { 0 };
                            add(menu, idle | mark, id + ACCESS, w.allow);
                        }
                    }
                }
                add(menu, idle, id + EJECT, w.eject);
            }
            line();
            let languages = CreatePopupMenu();
            for (i, other) in ALL.iter().enumerate() {
                let mark = if other.code == w.code { MF_CHECKED } else { 0 };
                add(languages, mark, LANGUAGE + i, other.language);
            }
            AppendMenuW(menu, MF_POPUP, languages as usize, wide("Language / Til / Язык").as_ptr());
            add(menu, 0, HELP, w.help);
            add(menu, 0, HIDE, w.hide);
            menu
        }
    }
}

fn show_menu(window: HWND) {
    let menu = with(|t| {
        if t.menu_open {
            return None;
        }
        t.read();
        t.menu_open = true;
        Some(t.menu())
    });
    let Some(Some(menu)) = menu else { return };
    // SAFETY: a valid window and menu. The menu only closes on a click elsewhere
    // if the window is in front, and needs a message afterwards to go away.
    unsafe {
        let mut at: POINT = zeroed();
        GetCursorPos(&mut at);
        SetForegroundWindow(window);
        TrackPopupMenu(menu, TPM_RIGHTBUTTON, at.x, at.y, 0, window, ptr::null());
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }
    with(|t| t.menu_open = false);
}

fn on_command(window: HWND, id: usize) {
    match id {
        TURN_ON => drop(with(|t| t.auto("on".into()))),
        HELP => ui::open(HOME),
        HIDE => {
            let Some(w) = with(|t| t.words) else { return };
            if dialog(window, w.hide_ask, w.hide_text, Some((w.hide_yes, w.hide_no))) {
                // SAFETY: our own window.
                unsafe { DestroyWindow(window) };
            }
        }
        id if (LANGUAGE..LANGUAGE + ALL.len()).contains(&id) => {
            let words = &ALL[id - LANGUAGE];
            ui::set_language(words.code);
            with(|t| {
                t.words = words;
                t.show();
            });
        }
        id if id >= DISK => {
            let found = with(|t| (t.shown.get((id - DISK) / 10).cloned(), t.words, t.busy));
            let Some((Some(volume), w, busy)) = found else { return };
            match (id - DISK) % 10 {
                OPEN => ui::open(&format!("{}\\", volume.drive)),
                _ if busy => {}
                ACCESS if volume.access == Access::Write => drop(with(|t| t.auto(format!("read-only {}", volume.id)))),
                ACCESS => {
                    let title = w.ask.replace("{}", &volume.name);
                    if dialog(window, &title, w.ask_text, Some((w.ask_yes, w.ask_no))) {
                        with(|t| t.auto(format!("write {}", volume.id)));
                    }
                }
                EJECT => drop(with(|t| {
                    t.start(move |_| Done::Ejected { ok: eject(&volume.disk), name: volume.name });
                })),
                _ => {}
            }
        }
        _ => {}
    }
}

fn on_done(window: HWND, done: Done) {
    let Some(w) = with(|t| {
        t.busy = false;
        t.words
    }) else {
        return;
    };
    match done {
        // The new state speaks for itself.
        Done::Elevated(Elevated::Done | Elevated::Refused) => {}
        Done::Elevated(Elevated::Failed) => drop(dialog(window, w.wrong, w.wrong_text, None)),
        Done::Ejected { name, ok } => drop(with(|t| {
            t.update();
            let (title, text) = if ok { (w.ejected, w.ejected_text) } else { (w.busy, w.busy_text) };
            t.notify(&title.replace("{}", &name), text, !ok);
        })),
    }
}

unsafe extern "system" fn on_message(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_TIMER => drop(with(|t| t.update())),
        ICON => match lparam as u32 & 0xffff {
            NIN_SELECT | WM_CONTEXTMENU => show_menu(window),
            NIN_BALLOONUSERCLICK => {
                if let Some(Some(drive)) = with(|t| t.clicked.take()) {
                    ui::open(&format!("{drive}\\"));
                }
            }
            _ => {}
        },
        SHOW => show_menu(window),
        DONE => on_done(window, *Box::from_raw(lparam as *mut Done)),
        WM_COMMAND => on_command(window, wparam & 0xffff),
        WM_DESTROY => {
            with(|t| Shell_NotifyIconW(NIM_DELETE, &t.data(0)));
            PostQuitMessage(0);
        }
        m if Some(&m) == TASKBAR_CREATED.get() => {
            with(|t| {
                t.added = false;
                t.show();
            });
        }
        _ => return DefWindowProcW(window, message, wparam, lparam),
    }
    0
}

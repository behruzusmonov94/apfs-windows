//! Small wrappers around the Windows calls that the icon needs.

use std::{ffi::OsStr, mem::zeroed, os::windows::ffi::OsStrExt, ptr};

use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, HWND},
    Globalization::GetUserDefaultUILanguage,
    System::{
        Registry::{RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ},
        Services::{
            CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
            SERVICE_QUERY_STATUS, SERVICE_RUNNING,
        },
        Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE},
    },
    UI::{
        Controls::{
            TaskDialogIndirect, TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TDCBF_OK_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
            TD_WARNING_ICON,
        },
        Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW},
        WindowsAndMessaging::{CreateIconFromResourceEx, HICON, LR_DEFAULTCOLOR, SW_HIDE, SW_SHOWNORMAL},
    },
};

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// Copies as much as fits, always with a NUL at the end.
pub fn fill(field: &mut [u16], text: &str) {
    let mut n = 0;
    for c in text.chars() {
        let mut units = [0; 2];
        let units = c.encode_utf16(&mut units);
        if n + units.len() >= field.len() {
            break;
        }
        field[n..n + units.len()].copy_from_slice(units);
        n += units.len();
    }
    field[n..].fill(0);
}

/// The image in an .ico file that fits best.
pub fn icon(file: &[u8], size: i32) -> HICON {
    let number = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap()) as usize;
    let entries = (6..).step_by(16).take(file[4] as usize);
    let width = |at: &usize| if file[*at] == 0 { 256 } else { file[*at] as i32 };
    // Rather too large than too small.
    let best = entries.min_by_key(|at| (width(at) < size, (width(at) - size).abs())).unwrap();
    let image = &file[number(best + 12)..][..number(best + 8)];
    // SAFETY: the pointer and length describe `image`.
    unsafe { CreateIconFromResourceEx(image.as_ptr(), image.len() as u32, 1, 0x30000, size, size, LR_DEFAULTCOLOR) }
}

/// Asks a question with two buttons, or only shows a text if there are none.
pub fn dialog(window: HWND, title: &str, text: &str, buttons: Option<(&str, &str)>) -> bool {
    const YES: i32 = 101;
    const NO: i32 = 102;
    let (caption, title, text) = (wide("APFS for Windows"), wide(title), wide(text));
    let words = buttons.map(|(yes, no)| (wide(yes), wide(no)));
    let list = words.as_ref().map(|(yes, no)| {
        [
            TASKDIALOG_BUTTON { nButtonID: YES, pszButtonText: yes.as_ptr() },
            TASKDIALOG_BUTTON { nButtonID: NO, pszButtonText: no.as_ptr() },
        ]
    });
    let mut pressed = 0;
    // SAFETY: zero is valid for all fields, and everything pointed to outlives the call.
    unsafe {
        let mut config: TASKDIALOGCONFIG = zeroed();
        config.cbSize = size_of::<TASKDIALOGCONFIG>() as u32;
        config.hwndParent = window;
        config.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION;
        config.pszWindowTitle = caption.as_ptr();
        config.Anonymous1.pszMainIcon = TD_WARNING_ICON;
        config.pszMainInstruction = title.as_ptr();
        config.pszContent = text.as_ptr();
        match &list {
            Some(list) => {
                config.cButtons = 2;
                config.pButtons = list.as_ptr();
                config.nDefaultButton = NO;
            }
            None => config.dwCommonButtons = TDCBF_OK_BUTTON,
        }
        TaskDialogIndirect(&config, &mut pressed, ptr::null_mut(), ptr::null_mut());
    }
    pressed == YES
}

/// Opens a folder or a web page.
pub fn open(target: &str) {
    let (verb, target) = (wide("open"), wide(target));
    // SAFETY: zero is valid for all other fields, and the strings outlive the call.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.lpVerb = verb.as_ptr();
        info.lpFile = target.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut info);
    }
}

pub enum Elevated {
    Done,
    Refused,
    Failed,
}

/// Runs a program as administrator, for which Windows asks the user, and waits.
pub fn run_elevated(window: usize, program: &OsStr, arguments: &str) -> Elevated {
    let (verb, program, arguments) = (wide("runas"), wide(program), wide(arguments));
    // SAFETY: as in `open`; the process handle is ours to close.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.hwnd = window as HWND;
        info.lpVerb = verb.as_ptr();
        info.lpFile = program.as_ptr();
        info.lpParameters = arguments.as_ptr();
        info.nShow = SW_HIDE;
        if ShellExecuteExW(&mut info) == 0 {
            return if GetLastError() == ERROR_CANCELLED { Elevated::Refused } else { Elevated::Failed };
        }
        let mut code = 1;
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        if code == 0 {
            Elevated::Done
        } else {
            Elevated::Failed
        }
    }
}

pub fn service_runs(name: &str) -> bool {
    // SAFETY: handles are checked and closed.
    unsafe {
        let manager = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return false;
        }
        let service = OpenServiceW(manager, wide(name).as_ptr(), SERVICE_QUERY_STATUS);
        let mut status = zeroed();
        let runs = !service.is_null()
            && QueryServiceStatus(service, &mut status) != 0
            && status.dwCurrentState == SERVICE_RUNNING;
        if !service.is_null() {
            CloseServiceHandle(service);
        }
        CloseServiceHandle(manager);
        runs
    }
}

const KEY: &str = r"Software\APFS for Windows";

/// Code of the language that the user chose here, or else in Windows.
pub fn language() -> String {
    let mut text = [0u16; 8];
    let mut bytes = size_of_val(&text) as u32;
    // SAFETY: the buffer has the given size, and the result ends with a NUL.
    let error = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(KEY).as_ptr(),
            wide("Language").as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if error == 0 {
        return String::from_utf16_lossy(&text).trim_end_matches('\0').to_owned();
    }
    // SAFETY: takes no arguments. The low 10 bits are the language without the region.
    match unsafe { GetUserDefaultUILanguage() } & 0x3ff {
        0x43 => "uz",
        0x19 => "ru",
        _ => "en",
    }
    .into()
}

pub fn set_language(code: &str) {
    let text = wide(code);
    // SAFETY: the pointer and size describe `text`.
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(KEY).as_ptr(),
            wide("Language").as_ptr(),
            REG_SZ,
            text.as_ptr().cast(),
            size_of_val(text.as_slice()) as u32,
        )
    };
}

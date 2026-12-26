//! The WinFsp binding: just the parts of its C API that a drive needs.
//! The DLL is loaded at run time so that a missing WinFsp gives a clear message.

use std::{
    collections::HashSet,
    ffi::{c_void, CStr},
    fs::File,
    io, mem,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice,
    sync::{Mutex, MutexGuard, OnceLock},
};

use vfs_core::{Error, FileHandle, FileId, Result, WritableFileSystem};
use windows_sys::Win32::{
    Foundation::{
        LocalFree, HMODULE, NTSTATUS, STATUS_ACCESS_DENIED, STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL,
        STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL, STATUS_END_OF_FILE, STATUS_FILE_CORRUPT_ERROR,
        STATUS_FILE_IS_A_DIRECTORY, STATUS_INTERNAL_ERROR, STATUS_INVALID_DEVICE_REQUEST, STATUS_IO_DEVICE_ERROR,
        STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY, STATUS_NOT_A_REPARSE_POINT, STATUS_NOT_SUPPORTED,
        STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND, STATUS_REPARSE,
        STATUS_SUCCESS,
    },
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR,
    },
    Storage::FileSystem::GetLogicalDrives,
    System::{
        LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH},
        Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ},
    },
};

use crate::view::{file_time_now, Entry, FileInfo, Node, View, MAX_NAME};

// ---- C declarations (winfsp.h, fsctl.h) ----

#[repr(C)]
struct VolumeParams {
    version: u16,
    sector_size: u16,
    sectors_per_allocation_unit: u16,
    max_component_length: u16,
    volume_creation_time: u64,
    volume_serial_number: u32,
    transact_timeout: u32,
    irp_timeout: u32,
    irp_capacity: u32,
    file_info_timeout: u32,
    flags: u32,
    prefix: [u16; 192],
    file_system_name: [u16; 16],
    additional_flags: u32,
    timeouts: [u32; 5],
    fsext_control_code: u32,
    reserved32: u32,
    reserved64: [u64; 2],
}

const CASE_SENSITIVE_SEARCH: u32 = 1 << 0;
const CASE_PRESERVED_NAMES: u32 = 1 << 1;
const UNICODE_ON_DISK: u32 = 1 << 2;
const PERSISTENT_ACLS: u32 = 1 << 3;
const REPARSE_POINTS: u32 = 1 << 4;
const READ_ONLY_VOLUME: u32 = 1 << 9;
const POST_CLEANUP_WHEN_MODIFIED_ONLY: u32 = 1 << 10;
const PASS_QUERY_DIRECTORY_FILE_NAME: u32 = 1 << 13;
const FLUSH_AND_PURGE_ON_CLEANUP: u32 = 1 << 14;
const UM_FILE_CONTEXT_IS_USER_CONTEXT2: u32 = 1 << 16;
const ALLOW_OPEN_IN_KERNEL_MODE: u32 = 1 << 24;

/// Bit in `additional_flags` that makes `timeouts[0]` count.
const VOLUME_INFO_TIMEOUT_VALID: u32 = 1 << 0;

/// Bits of the `Cleanup` flags.
const CLEANUP_DELETE: u32 = 0x01;
const CLEANUP_SET_LAST_WRITE_TIME: u32 = 0x40;

/// `CreateOptions` bit for directories.
const FILE_DIRECTORY_FILE: u32 = 1;

#[repr(C)]
struct VolumeInfo {
    total_size: u64,
    free_size: u64,
    label_length: u16,
    label: [u16; 32],
}

#[repr(C)]
struct OpenFileInfo {
    info: FileInfo,
    normalized_name: *mut u16,
    normalized_name_size: u16,
}

#[repr(C)]
struct DirInfo {
    size: u16,
    info: FileInfo,
    next_offset: [u64; 3],
    name: [u16; MAX_NAME],
}
const DIR_INFO_HEADER: usize = mem::offset_of!(DirInfo, name);

/// Start of `FSP_FILE_SYSTEM`; the rest is private to WinFsp.
#[repr(C)]
struct FspFileSystem {
    version: u16,
    user_context: *mut c_void,
}

type Fs = *mut FspFileSystem;
type Unused = Option<unsafe extern "C" fn() -> NTSTATUS>;
type ReparseByName = unsafe extern "C" fn(Fs, *mut c_void, *const u16, u8, *mut c_void, *mut usize) -> NTSTATUS;

#[repr(C)]
struct Interface {
    get_volume_info: unsafe extern "C" fn(Fs, *mut VolumeInfo) -> NTSTATUS,
    set_volume_label: unsafe extern "C" fn() -> NTSTATUS,
    get_security_by_name: unsafe extern "C" fn(Fs, *mut u16, *mut u32, PSECURITY_DESCRIPTOR, *mut usize) -> NTSTATUS,
    create: unsafe extern "C" fn(
        Fs,
        *const u16,
        u32,
        u32,
        u32,
        PSECURITY_DESCRIPTOR,
        u64,
        *mut *mut c_void,
        *mut FileInfo,
    ) -> NTSTATUS,
    open: unsafe extern "C" fn(Fs, *const u16, u32, u32, *mut *mut c_void, *mut FileInfo) -> NTSTATUS,
    overwrite: unsafe extern "C" fn(Fs, *mut c_void, u32, u8, u64, *mut FileInfo) -> NTSTATUS,
    cleanup: unsafe extern "C" fn(Fs, *mut c_void, *const u16, u32),
    close: unsafe extern "C" fn(Fs, *mut c_void),
    read: unsafe extern "C" fn(Fs, *mut c_void, *mut c_void, u64, u32, *mut u32) -> NTSTATUS,
    write: unsafe extern "C" fn(Fs, *mut c_void, *const c_void, u64, u32, u8, u8, *mut u32, *mut FileInfo) -> NTSTATUS,
    flush: unsafe extern "C" fn(Fs, *mut c_void, *mut FileInfo) -> NTSTATUS,
    get_file_info: unsafe extern "C" fn(Fs, *mut c_void, *mut FileInfo) -> NTSTATUS,
    set_basic_info: unsafe extern "C" fn(Fs, *mut c_void, u32, u64, u64, u64, u64, *mut FileInfo) -> NTSTATUS,
    set_file_size: unsafe extern "C" fn(Fs, *mut c_void, u64, u8, *mut FileInfo) -> NTSTATUS,
    can_delete: Unused,
    rename: unsafe extern "C" fn(Fs, *mut c_void, *const u16, *const u16, u8) -> NTSTATUS,
    get_security: unsafe extern "C" fn(Fs, *mut c_void, PSECURITY_DESCRIPTOR, *mut usize) -> NTSTATUS,
    set_security: unsafe extern "C" fn() -> NTSTATUS,
    read_directory:
        unsafe extern "C" fn(Fs, *mut c_void, *const u16, *const u16, *mut c_void, u32, *mut u32) -> NTSTATUS,
    resolve_reparse_points:
        unsafe extern "C" fn(Fs, *mut u16, u32, u8, *mut c_void, *mut c_void, *mut usize) -> NTSTATUS,
    get_reparse_point: unsafe extern "C" fn(Fs, *mut c_void, *const u16, *mut c_void, *mut usize) -> NTSTATUS,
    set_reparse_point: unsafe extern "C" fn() -> NTSTATUS,
    delete_reparse_point: unsafe extern "C" fn() -> NTSTATUS,
    get_stream_info: Unused,
    get_dir_info_by_name: unsafe extern "C" fn(Fs, *mut c_void, *const u16, *mut DirInfo) -> NTSTATUS,
    control: Unused,
    set_delete: unsafe extern "C" fn(Fs, *mut c_void, *const u16, u8) -> NTSTATUS,
    create_ex: Unused,
    overwrite_ex: Unused,
    get_ea: Unused,
    set_ea: Unused,
    obsolete0: Unused,
    dispatcher_stopped: Unused,
    reserved: [Unused; 31],
}

// The same checks winfsp.h makes.
const _: () = {
    assert!(mem::size_of::<VolumeParams>() == 504);
    assert!(mem::offset_of!(VolumeParams, additional_flags) == 456);
    assert!(mem::size_of::<VolumeInfo>() == 88);
    assert!(mem::size_of::<FileInfo>() == 72);
    assert!(DIR_INFO_HEADER == 104);
    assert!(mem::size_of::<Interface>() == 64 * mem::size_of::<usize>());
};

macro_rules! api {
    ($($field:ident = $symbol:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Api { $($field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }
        impl Api {
            fn from_module(module: HMODULE) -> Result<Self> {
                Ok(Self { $($field: {
                    let name: &CStr = $symbol;
                    // SAFETY: `name` is NUL-terminated and the types are those in winfsp.h.
                    unsafe {
                        let f = GetProcAddress(module, name.as_ptr().cast()).ok_or_else(|| {
                            Error::unsupported("this WinFsp version is too old; install a newer one")
                        })?;
                        mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(f)
                    }
                },)* })
            }
        }
    };
}

api! {
    create = c"FspFileSystemCreate": fn(*const u16, *const VolumeParams, *const Interface, *mut Fs) -> NTSTATUS;
    delete = c"FspFileSystemDelete": fn(Fs);
    set_mount_point = c"FspFileSystemSetMountPoint": fn(Fs, *const u16) -> NTSTATUS;
    remove_mount_point = c"FspFileSystemRemoveMountPoint": fn(Fs);
    start_dispatcher = c"FspFileSystemStartDispatcher": fn(Fs, u32) -> NTSTATUS;
    stop_dispatcher = c"FspFileSystemStopDispatcher": fn(Fs);
    add_dir_info = c"FspFileSystemAddDirInfo": fn(*const DirInfo, *mut c_void, u32, *mut u32) -> u8;
    find_reparse_point = c"FspFileSystemFindReparsePoint": fn(Fs, ReparseByName, *mut c_void, *mut u16, *mut u32) -> u8;
    resolve_reparse_points = c"FspFileSystemResolveReparsePoints": fn(Fs, ReparseByName, *mut c_void, *mut u16, u32, u8, *mut c_void, *mut c_void, *mut usize) -> NTSTATUS;
}

impl Api {
    fn load() -> Result<Self> {
        let missing =
            || Error::unsupported("WinFsp is not installed; get it from https://github.com/winfsp/winfsp/releases");
        let key = wide("Software\\WOW6432Node\\WinFsp");
        let value = wide("InstallDir");
        let mut buf = [0u16; 512];
        let mut size = mem::size_of_val(&buf) as u32;
        // SAFETY: `size` is the byte size of `buf`; the strings are NUL-terminated.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status != 0 {
            return Err(missing());
        }
        let dir = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]);
        let arch = if cfg!(target_arch = "aarch64") { "a64" } else { "x64" };
        // The full path, so that a DLL planted next to this program is never loaded.
        let path = wide(&format!("{}\\bin\\winfsp-{arch}.dll", dir.trim_end_matches('\\')));
        // SAFETY: `path` is NUL-terminated. The module is never unloaded.
        let module = unsafe { LoadLibraryExW(path.as_ptr(), ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
        if module.is_null() {
            return Err(missing());
        }
        Self::from_module(module)
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// # Safety
/// `p` must be null or point to a NUL-terminated string that outlives the result.
unsafe fn from_wide<'a>(p: *const u16) -> Option<&'a [u16]> {
    if p.is_null() {
        return None;
    }
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    Some(slice::from_raw_parts(p, len))
}

// ---- Mounting ----

struct State {
    api: Api,
    view: View,
    /// The same rights for everyone. macOS owners mean nothing on this machine.
    security: Vec<u8>,
    /// Addresses of all [`Open`] files. Windows does not close everything before
    /// the drive goes away, and what is left would keep the disk open.
    open: Mutex<HashSet<usize>>,
}

/// A mounted drive; dropping it unmounts.
pub struct Mount {
    fs: Fs,
    // Referenced by WinFsp until the filesystem is deleted.
    state: Box<State>,
    _interface: Box<Interface>,
    drive: String,
    /// False if only this user session can see the drive.
    pub visible_to_all: bool,
}

/// Fails with a helpful message if WinFsp cannot be used.
pub fn check_installed() -> Result<()> {
    Api::load().map(drop)
}

/// First unused drive letter from E: on.
pub fn first_free_drive() -> Option<String> {
    // SAFETY: no preconditions.
    let used = unsafe { GetLogicalDrives() };
    ('E'..='Z').find(|&c| used & (1 << (c as u32 - 'A' as u32)) == 0).map(|c| format!("{c}:"))
}

impl Mount {
    /// Mounts `view` at `drive`, for example `E:`.
    pub fn new(view: View, drive: &str) -> Result<Self> {
        let letter = match drive.as_bytes() {
            [c, b':'] if c.is_ascii_alphabetic() => c.to_ascii_uppercase() as char,
            _ => return Err(Error::unsupported("the mount point must be a drive letter such as E:")),
        };
        let drive = format!("{letter}:");
        // SAFETY: no preconditions.
        if unsafe { GetLogicalDrives() } & (1 << (letter as u32 - 'A' as u32)) != 0 {
            return Err(Error::unsupported(format!("{drive} is already in use")));
        }
        let params = volume_params(&view);
        let security = security_descriptor(view.writer().is_some())?;
        let state = Box::new(State { api: Api::load()?, security, view, open: Mutex::default() });
        let interface = Box::new(interface());
        let device = wide("WinFsp.Disk");
        let mut raw: Fs = ptr::null_mut();
        // SAFETY: all pointers are valid, and `interface` lives as long as the filesystem.
        check("create the drive", unsafe { (state.api.create)(device.as_ptr(), &params, &*interface, &mut raw) })?;
        let mut mount = Mount { fs: raw, state, _interface: interface, drive, visible_to_all: true };
        // SAFETY: `raw` was just created; `state` is boxed, so its address is stable.
        unsafe {
            (*raw).user_context = (&*mount.state as *const State).cast_mut().cast();
            check("start the drive", (mount.state.api.start_dispatcher)(raw, 0))?;
            // Going through the Windows Mount Manager (needs Administrator) makes the drive
            // visible in Explorer; a plain letter exists only in this logon session.
            let global = wide(&format!("\\\\.\\{}", mount.drive));
            if (mount.state.api.set_mount_point)(raw, global.as_ptr()) < 0 {
                mount.visible_to_all = false;
                let local = wide(&mount.drive);
                check("assign the drive letter", (mount.state.api.set_mount_point)(raw, local.as_ptr()))?;
            }
        }
        Ok(mount)
    }

    /// Has Windows hand over what open files still have in its cache.
    pub fn flush(&self) {
        let drive = format!(r"\\.\{}", self.drive);
        if let Ok(volume) = File::options().read(true).write(true).open(drive) {
            let _ = volume.sync_all();
        }
    }

    pub fn drive(&self) -> &str {
        &self.drive
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if self.state.view.writer().is_some() {
            self.flush();
        }
        // SAFETY: `fs` is valid; each of these is allowed whether or not the
        // dispatcher runs or a mount point is set.
        unsafe {
            (self.state.api.remove_mount_point)(self.fs);
            (self.state.api.stop_dispatcher)(self.fs);
            (self.state.api.delete)(self.fs);
        }
        for ctx in self.state.open.lock().unwrap().drain() {
            // SAFETY: made by `into_context` and not closed; nothing calls back any more.
            drop(unsafe { Box::from_raw(ctx as *mut Open) });
        }
    }
}

fn check(what: &str, status: NTSTATUS) -> Result<()> {
    if status >= 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("could not {what} (WinFsp status {status:#010X})")).into())
    }
}

fn volume_params(view: &View) -> VolumeParams {
    let options = &view.options;
    // Nothing changes behind the back of WinFsp, so let Windows cache for good.
    const FOREVER: u32 = u32::MAX;
    let mut flags = CASE_PRESERVED_NAMES
        | UNICODE_ON_DISK
        | REPARSE_POINTS
        | POST_CLEANUP_WHEN_MODIFIED_ONLY
        | PASS_QUERY_DIRECTORY_FILE_NAME
        | UM_FILE_CONTEXT_IS_USER_CONTEXT2
        | ALLOW_OPEN_IN_KERNEL_MODE;
    if options.case_sensitive {
        flags |= CASE_SENSITIVE_SEARCH;
    }
    flags |= match view.writer() {
        // Written data must not stay in a cache that is lost when the drive closes.
        Some(_) => FLUSH_AND_PURGE_ON_CLEANUP,
        None => READ_ONLY_VOLUME | PERSISTENT_ACLS,
    };
    let mut file_system_name = [0; 16];
    for (to, from) in file_system_name[..15].iter_mut().zip(options.fs_name.encode_utf16()) {
        *to = from;
    }
    VolumeParams {
        version: mem::size_of::<VolumeParams>() as u16,
        sector_size: 4096,
        sectors_per_allocation_unit: 1,
        max_component_length: 0,
        volume_creation_time: 0,
        // Any stable value will do; this one follows from the label and size.
        volume_serial_number: options
            .label
            .bytes()
            .fold(options.total_bytes as u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)),
        transact_timeout: 0,
        irp_timeout: 0,
        irp_capacity: 0,
        file_info_timeout: FOREVER,
        flags,
        prefix: [0; 192],
        file_system_name,
        additional_flags: VOLUME_INFO_TIMEOUT_VALID,
        timeouts: [1000, 0, 0, 0, 0], // the free space changes
        fsext_control_code: 0,
        reserved32: 0,
        reserved64: [0; 2],
    }
}

fn security_descriptor(writable: bool) -> Result<Vec<u8>> {
    let rights = if writable { "FA" } else { "FRFX" };
    let sddl = wide(&format!("O:BAG:BAD:P(A;;{rights};;;WD)"));
    let (mut sd, mut size) = (ptr::null_mut(), 0);
    // SAFETY: on success `sd` points to `size` bytes that must go to LocalFree.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, &mut size) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let bytes = slice::from_raw_parts(sd as *const u8, size as usize).to_vec();
        LocalFree(sd);
        Ok(bytes)
    }
}

// ---- Callbacks ----

struct Open {
    node: Mutex<Node>,
    /// Opened by the first read, so that unreadable files still have properties.
    handle: OnceLock<std::result::Result<Box<dyn FileHandle>, NTSTATUS>>,
    /// The listing being read, taken when it was started.
    entries: Mutex<Vec<Entry>>,
}

impl Open {
    fn into_context(node: Node) -> *mut c_void {
        let open = Self { node: Mutex::new(node), handle: OnceLock::new(), entries: Mutex::default() };
        Box::into_raw(Box::new(open)).cast()
    }

    fn node(&self) -> MutexGuard<'_, Node> {
        self.node.lock().unwrap()
    }
}

fn status(e: &Error) -> NTSTATUS {
    match e {
        Error::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        Error::NotADirectory => STATUS_OBJECT_PATH_NOT_FOUND,
        Error::NotAFile => STATUS_FILE_IS_A_DIRECTORY,
        Error::AlreadyExists => STATUS_OBJECT_NAME_COLLISION,
        Error::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        Error::NoSpace => STATUS_DISK_FULL,
        Error::Unsupported(_) => STATUS_NOT_SUPPORTED,
        Error::Corrupt(_) => STATUS_FILE_CORRUPT_ERROR,
        Error::Io(e) if e.kind() == io::ErrorKind::PermissionDenied => STATUS_ACCESS_DENIED,
        Error::Io(e) if e.kind() == io::ErrorKind::ReadOnlyFilesystem => STATUS_MEDIA_WRITE_PROTECTED,
        Error::Io(_) => STATUS_IO_DEVICE_ERROR,
    }
}

/// Runs a callback body, turning errors and panics into status codes.
fn guard(f: impl FnOnce() -> std::result::Result<(), NTSTATUS>) -> NTSTATUS {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => STATUS_SUCCESS,
        Ok(Err(status)) => status,
        Err(_) => STATUS_INTERNAL_ERROR,
    }
}

// SAFETY (all callbacks): WinFsp passes the pointers its header documents. `fs`
// carries the `State` set in `Mount::new`, and file contexts come from `open`.

unsafe fn state<'a>(fs: Fs) -> &'a State {
    &*((*fs).user_context as *const State)
}

unsafe fn context<'a>(ctx: *mut c_void) -> &'a Open {
    &*(ctx as *const Open)
}

fn writer(state: &State) -> std::result::Result<&dyn WritableFileSystem, NTSTATUS> {
    state.view.writer().ok_or(STATUS_MEDIA_WRITE_PROTECTED)
}

/// Copies `data` out following the usual in/out size protocol.
unsafe fn copy_out(
    data: &[u8],
    buffer: *mut c_void,
    size: *mut usize,
    too_small: NTSTATUS,
) -> std::result::Result<(), NTSTATUS> {
    if size.is_null() {
        return Ok(());
    }
    let capacity = mem::replace(&mut *size, data.len());
    if capacity < data.len() {
        return Err(too_small);
    }
    if !buffer.is_null() {
        ptr::copy_nonoverlapping(data.as_ptr(), buffer.cast(), data.len());
    }
    Ok(())
}

fn interface() -> Interface {
    Interface {
        get_volume_info,
        set_volume_label: not_supported,
        get_security_by_name,
        create,
        open,
        overwrite,
        cleanup,
        close,
        read,
        write,
        flush,
        get_file_info,
        set_basic_info,
        set_file_size,
        can_delete: None,
        rename,
        get_security,
        set_security: not_supported,
        read_directory,
        resolve_reparse_points,
        get_reparse_point,
        set_reparse_point: not_supported,
        delete_reparse_point: not_supported,
        get_stream_info: None,
        get_dir_info_by_name,
        control: None,
        set_delete,
        create_ex: None,
        overwrite_ex: None,
        get_ea: None,
        set_ea: None,
        obsolete0: None,
        dispatcher_stopped: None,
        reserved: [None; 31],
    }
}

/// Stands in for several operations. It ignores its arguments, which the x64
/// and ARM64 calling conventions allow because the caller cleans up.
unsafe extern "C" fn not_supported() -> NTSTATUS {
    STATUS_INVALID_DEVICE_REQUEST
}

unsafe extern "C" fn create(
    fs: Fs,
    name: *const u16,
    create_options: u32,
    _granted_access: u32,
    _attributes: u32,
    _security: PSECURITY_DESCRIPTOR,
    _allocation_size: u64,
    ctx: *mut *mut c_void,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard(|| {
        let state = state(fs);
        writer(state)?;
        let is_dir = create_options & FILE_DIRECTORY_FILE != 0;
        let node = state.view.create(from_wide(name).unwrap_or(&[]), is_dir).map_err(|e| status(&e))?;
        return_node(state, node, ctx, info);
        Ok(())
    })
}

unsafe extern "C" fn overwrite(
    fs: Fs,
    ctx: *mut c_void,
    _attributes: u32,
    _replace_attributes: u8,
    _allocation_size: u64,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard(|| {
        let state = state(fs);
        let id = context(ctx).node().id;
        writer(state)?;
        state.view.set_size(id, 0).map_err(|e| status(&e))?;
        touch(state, id)?;
        current_info(state, ctx, info)
    })
}

/// The last handle was closed. Errors cannot be returned from here.
unsafe extern "C" fn cleanup(fs: Fs, ctx: *mut c_void, name: *const u16, flags: u32) {
    guard(|| {
        let state = state(fs);
        let result = if flags & CLEANUP_DELETE != 0 {
            state.view.remove(from_wide(name).unwrap_or(&[]))
        } else if flags & CLEANUP_SET_LAST_WRITE_TIME != 0 {
            let id = context(ctx).node().id;
            state.view.set_times(id, 0, 0, file_time_now())
        } else {
            Ok(())
        };
        if let Err(e) = result {
            eprintln!("apfs: {}: {e}", context(ctx).node().path.escape_debug());
        }
        Ok(())
    });
}

unsafe extern "C" fn write(
    fs: Fs,
    ctx: *mut c_void,
    buffer: *const c_void,
    offset: u64,
    length: u32,
    to_end_of_file: u8,
    constrained: u8,
    transferred: *mut u32,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard(|| {
        *transferred = 0;
        let state = state(fs);
        let writer = writer(state)?;
        let id = context(ctx).node().id;
        let mut data = slice::from_raw_parts(buffer as *const u8, length as usize);
        let mut offset = offset;
        if to_end_of_file != 0 || constrained != 0 {
            let size = writer.metadata(id).map_err(|e| status(&e))?.size;
            if constrained != 0 {
                // Windows writes back whole pages, which must not make the file longer.
                data = &data[..size.saturating_sub(offset).min(length as u64) as usize];
            } else {
                offset = size;
            }
        }
        if !data.is_empty() {
            state.view.write(id, offset, data, constrained != 0).map_err(|e| status(&e))?;
            if constrained == 0 {
                touch(state, id)?;
            }
        }
        *transferred = data.len() as u32;
        current_info(state, ctx, info)
    })
}

/// Flushes one file or, without a context, the whole drive; both are the same here.
unsafe extern "C" fn flush(fs: Fs, ctx: *mut c_void, info: *mut FileInfo) -> NTSTATUS {
    guard(|| {
        let state = state(fs);
        if let Some(writer) = state.view.writer() {
            writer.sync().map_err(|e| status(&e))?;
        }
        if ctx.is_null() {
            return Ok(());
        }
        current_info(state, ctx, info)
    })
}

/// Windows attributes have no place on an APFS volume and are ignored.
unsafe extern "C" fn set_basic_info(
    fs: Fs,
    ctx: *mut c_void,
    _attributes: u32,
    created: u64,
    accessed: u64,
    modified: u64,
    _changed: u64,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard(|| {
        let state = state(fs);
        writer(state)?;
        if (created, accessed, modified) != (0, 0, 0) {
            let id = context(ctx).node().id;
            state.view.set_times(id, created, accessed, modified).map_err(|e| status(&e))?;
        }
        current_info(state, ctx, info)
    })
}

unsafe extern "C" fn set_file_size(
    fs: Fs,
    ctx: *mut c_void,
    size: u64,
    is_allocation_size: u8,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard(|| {
        let state = state(fs);
        let writer = writer(state)?;
        let id = context(ctx).node().id;
        // A file never exceeds its allocation, and more than its size is not kept.
        if is_allocation_size == 0 || size < writer.metadata(id).map_err(|e| status(&e))?.size {
            state.view.set_size(id, size).map_err(|e| status(&e))?;
        } else {
            state.view.check_size(id, size).map_err(|e| status(&e))?;
        }
        if is_allocation_size == 0 {
            touch(state, id)?;
        }
        current_info(state, ctx, info)
    })
}

unsafe extern "C" fn set_delete(fs: Fs, _: *mut c_void, name: *const u16, delete: u8) -> NTSTATUS {
    guard(|| {
        let state = state(fs);
        writer(state)?;
        if delete != 0 {
            state.view.check_remove(from_wide(name).unwrap_or(&[])).map_err(|e| status(&e))?;
        }
        Ok(())
    })
}

unsafe extern "C" fn rename(fs: Fs, ctx: *mut c_void, name: *const u16, new_name: *const u16, replace: u8) -> NTSTATUS {
    guard(|| {
        let state = state(fs);
        writer(state)?;
        let (from, to) = (from_wide(name).unwrap_or(&[]), from_wide(new_name).unwrap_or(&[]));
        *context(ctx).node() = state.view.rename(from, to, replace != 0).map_err(|e| status(&e))?;
        Ok(())
    })
}

unsafe extern "C" fn get_volume_info(fs: Fs, out: *mut VolumeInfo) -> NTSTATUS {
    guard(|| {
        let options = &state(fs).view.options;
        let out = &mut *out;
        (out.total_size, out.free_size) = state(fs).view.space().map_err(|e| status(&e))?;
        let mut len = 0;
        for (to, from) in out.label.iter_mut().zip(options.label.encode_utf16()) {
            *to = from;
            len += 2;
        }
        out.label_length = len;
        Ok(())
    })
}

unsafe extern "C" fn get_security_by_name(
    fs: Fs,
    name: *mut u16,
    attributes: *mut u32,
    descriptor: PSECURITY_DESCRIPTOR,
    size: *mut usize,
) -> NTSTATUS {
    guard(|| {
        let state = state(fs);
        let node = match state.view.find(from_wide(name).unwrap_or(&[])) {
            Ok(node) => node,
            Err(e) => {
                // The path may lead through a symbolic link, which WinFsp then resolves.
                let through_link =
                    (state.api.find_reparse_point)(fs, reparse_by_name, ptr::null_mut(), name, attributes) != 0;
                return Err(if through_link { STATUS_REPARSE } else { status(&e) });
            }
        };
        if !attributes.is_null() {
            *attributes = node.info.attributes;
        }
        copy_out(&state.security, descriptor, size, STATUS_BUFFER_OVERFLOW)
    })
}

unsafe extern "C" fn open(
    fs: Fs,
    name: *const u16,
    _create_options: u32,
    _granted_access: u32,
    ctx: *mut *mut c_void,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard(|| {
        let state = state(fs);
        let node = state.view.find(from_wide(name).unwrap_or(&[])).map_err(|e| status(&e))?;
        return_node(state, node, ctx, info);
        Ok(())
    })
}

/// Finishes opening or creating a file.
unsafe fn return_node(state: &State, node: Node, ctx: *mut *mut c_void, info: *mut FileInfo) {
    if !state.view.options.case_sensitive {
        // Tell Windows the real spelling, so all spellings share one cache entry.
        // WinFsp documents `info` as the start of an OpenFileInfo here.
        let out = &mut *info.cast::<OpenFileInfo>();
        let path: Vec<u16> = node.path.encode_utf16().collect();
        if path.len() * 2 <= out.normalized_name_size as usize {
            ptr::copy_nonoverlapping(path.as_ptr(), out.normalized_name, path.len());
            out.normalized_name_size = (path.len() * 2) as u16;
        }
    }
    *info = node.info;
    state.view.opened(node.id);
    *ctx = Open::into_context(node);
    state.open.lock().unwrap().insert(*ctx as usize);
}

/// Marks a file as modified now. `cleanup` does so too, but Windows keeps showing
/// the properties it got last, so they should already have the new time. Not for
/// delayed writes from the cache: a program may have set another time meanwhile,
/// and WinFsp ignores the properties returned for them. After changing a file in
/// place, Windows can therefore show the old time until it forgets the file.
fn touch(state: &State, id: FileId) -> std::result::Result<(), NTSTATUS> {
    state.view.set_times(id, 0, 0, file_time_now()).map_err(|e| status(&e))
}

unsafe fn current_info(state: &State, ctx: *mut c_void, info: *mut FileInfo) -> std::result::Result<(), NTSTATUS> {
    let mut node = context(ctx).node();
    // Nothing changes on a read-only drive.
    if state.view.writer().is_some() {
        node.info = state.view.refresh(&node).map_err(|e| status(&e))?;
    }
    *info = node.info;
    Ok(())
}

unsafe extern "C" fn close(fs: Fs, ctx: *mut c_void) {
    guard(|| {
        let state = state(fs);
        state.open.lock().unwrap().remove(&(ctx as usize));
        let open = Box::from_raw(ctx as *mut Open);
        state.view.closed(open.node().id);
        Ok(())
    });
}

unsafe extern "C" fn read(
    fs: Fs,
    ctx: *mut c_void,
    buffer: *mut c_void,
    offset: u64,
    length: u32,
    transferred: *mut u32,
) -> NTSTATUS {
    guard(|| {
        *transferred = 0;
        let open = context(ctx);
        let handle = open.handle.get_or_init(|| state(fs).view.fs.open(open.node().id).map_err(|e| status(&e)));
        let handle = handle.as_ref().map_err(|&s| s)?;
        let buf = slice::from_raw_parts_mut(buffer as *mut u8, length as usize);
        *transferred = handle.read_at(buf, offset).map_err(|e| status(&e))? as u32;
        if *transferred == 0 && length != 0 {
            return Err(STATUS_END_OF_FILE);
        }
        Ok(())
    })
}

unsafe extern "C" fn get_file_info(fs: Fs, ctx: *mut c_void, info: *mut FileInfo) -> NTSTATUS {
    guard(|| current_info(state(fs), ctx, info))
}

unsafe extern "C" fn get_security(
    fs: Fs,
    _: *mut c_void,
    descriptor: PSECURITY_DESCRIPTOR,
    size: *mut usize,
) -> NTSTATUS {
    guard(|| copy_out(&state(fs).security, descriptor, size, STATUS_BUFFER_OVERFLOW))
}

fn dir_info(name: &[u16], info: &FileInfo) -> DirInfo {
    let mut out = DirInfo {
        size: (DIR_INFO_HEADER + name.len() * 2) as u16,
        info: *info,
        next_offset: [0; 3],
        name: [0; MAX_NAME],
    };
    out.name[..name.len()].copy_from_slice(name);
    out
}

unsafe extern "C" fn read_directory(
    fs: Fs,
    ctx: *mut c_void,
    _pattern: *const u16,
    marker: *const u16,
    buffer: *mut c_void,
    length: u32,
    transferred: *mut u32,
) -> NTSTATUS {
    const DOT: &[u16] = &[b'.' as u16];
    const DOT_DOT: &[u16] = &[b'.' as u16; 2];
    guard(|| {
        let (state, open) = (state(fs), context(ctx));
        let node = open.node().clone();
        if !node.is_dir() {
            return Err(STATUS_NOT_A_DIRECTORY);
        }
        let mut entries = open.entries.lock().unwrap();
        if marker.is_null() || entries.is_empty() {
            *entries = state.view.list(&node).map_err(|e| status(&e))?;
        }
        // Returns false once the buffer is full.
        let add = |name: &[u16], info: &FileInfo| {
            (state.api.add_dir_info)(&dir_info(name, info), buffer, length, transferred) != 0
        };
        let mut marker = from_wide(marker);
        if node.id != state.view.fs.root() {
            if marker.is_none() && !add(DOT, &node.info) {
                return Ok(());
            }
            if marker.is_none() || marker == Some(DOT) {
                if !add(DOT_DOT, &node.info) {
                    return Ok(());
                }
                marker = None;
            } else if marker == Some(DOT_DOT) {
                marker = None;
            }
        }
        for e in View::after(&entries, marker) {
            if !add(&e.name, &e.info) {
                return Ok(());
            }
        }
        // A null entry marks the end of the directory.
        (state.api.add_dir_info)(ptr::null(), buffer, length, transferred);
        Ok(())
    })
}

unsafe extern "C" fn get_dir_info_by_name(fs: Fs, ctx: *mut c_void, name: *const u16, out: *mut DirInfo) -> NTSTATUS {
    guard(|| {
        let name = String::from_utf16(from_wide(name).unwrap_or(&[])).map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;
        let node = state(fs).view.child(&context(ctx).node(), &name).map_err(|e| status(&e))?;
        let stored: Vec<u16> = node.path.rsplit('\\').next().unwrap_or("").encode_utf16().collect();
        if stored.len() > MAX_NAME {
            return Err(STATUS_OBJECT_NAME_NOT_FOUND);
        }
        // Copy only the used part: the caller's buffer need not hold a full DirInfo.
        let info = dir_info(&stored, &node.info);
        ptr::copy_nonoverlapping((&info as *const DirInfo).cast::<u8>(), out.cast::<u8>(), info.size as usize);
        Ok(())
    })
}

unsafe extern "C" fn reparse_by_name(
    fs: Fs,
    _: *mut c_void,
    name: *const u16,
    _is_directory: u8,
    buffer: *mut c_void,
    size: *mut usize,
) -> NTSTATUS {
    guard(|| {
        let view = &state(fs).view;
        let node = view.find(from_wide(name).unwrap_or(&[])).map_err(|e| status(&e))?;
        if !node.is_link() {
            return Err(STATUS_NOT_A_REPARSE_POINT);
        }
        if buffer.is_null() {
            return Ok(());
        }
        copy_out(&view.reparse_data(&node).map_err(|e| status(&e))?, buffer, size, STATUS_BUFFER_TOO_SMALL)
    })
}

unsafe extern "C" fn resolve_reparse_points(
    fs: Fs,
    name: *mut u16,
    index: u32,
    resolve_last: u8,
    io_status: *mut c_void,
    buffer: *mut c_void,
    size: *mut usize,
) -> NTSTATUS {
    let resolve = state(fs).api.resolve_reparse_points;
    resolve(fs, reparse_by_name, ptr::null_mut(), name, index, resolve_last, io_status, buffer, size)
}

unsafe extern "C" fn get_reparse_point(
    fs: Fs,
    ctx: *mut c_void,
    _name: *const u16,
    buffer: *mut c_void,
    size: *mut usize,
) -> NTSTATUS {
    guard(|| {
        let node = context(ctx).node();
        if !node.is_link() {
            return Err(STATUS_NOT_A_REPARSE_POINT);
        }
        let data = state(fs).view.reparse_data(&node).map_err(|e| status(&e))?;
        copy_out(&data, buffer, size, STATUS_BUFFER_TOO_SMALL)
    })
}

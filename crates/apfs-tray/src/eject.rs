//! Safe removal, like "Safely Remove Hardware" in the taskbar.

use std::{fs::OpenOptions, mem::zeroed, os::windows::fs::OpenOptionsExt, os::windows::io::AsRawHandle, ptr};

use windows_sys::Win32::{
    Devices::{
        DeviceAndDriverInstallation::{
            CM_Get_DevNode_Registry_PropertyW, CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW,
            CM_Get_Device_Interface_PropertyW, CM_Get_Parent, CM_Locate_DevNodeW, CM_Query_And_Remove_SubTreeW,
            CM_Request_Device_EjectW, CM_DEVCAP_REMOVABLE, CM_DRP_CAPABILITIES, CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            CM_LOCATE_DEVNODE_NORMAL, CM_REMOVE_NO_RESTART, CR_SUCCESS,
        },
        Properties::DEVPKEY_Device_InstanceId,
    },
    Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE},
    System::{
        Ioctl::{GUID_DEVINTERFACE_DISK, IOCTL_STORAGE_GET_DEVICE_NUMBER, STORAGE_DEVICE_NUMBER},
        IO::DeviceIoControl,
    },
};

use crate::ui::wide;

/// Ejects a disk such as `\\.\PhysicalDrive1`. The service saves and closes its
/// drives when Windows asks for it. False if something still uses the disk.
pub fn eject(disk: &str) -> bool {
    let Some(device) = number(disk).and_then(find) else { return false };
    let mut veto = 0;
    let mut name = [0u16; 260];
    // SAFETY: valid pointers. With room for the reason, Windows shows no message itself.
    unsafe {
        let (name, length) = (name.as_mut_ptr(), name.len() as u32);
        match removable(device) {
            Some(device) => CM_Request_Device_EjectW(device, &mut veto, name, length, 0) == CR_SUCCESS,
            // Built in or virtual. Windows lets only administrators remove these.
            None => CM_Query_And_Remove_SubTreeW(device, &mut veto, name, length, CM_REMOVE_NO_RESTART) == CR_SUCCESS,
        }
    }
}

/// Number of a disk. Asking for it needs no rights, unlike reading.
fn number(path: &str) -> Option<u32> {
    let file = OpenOptions::new().access_mode(0).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(path).ok()?;
    // SAFETY: the result has the size given.
    unsafe {
        let mut number: STORAGE_DEVICE_NUMBER = zeroed();
        let mut returned = 0;
        let ok = DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            ptr::null(),
            0,
            (&raw mut number).cast(),
            size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            &mut returned,
            ptr::null_mut(),
        );
        (ok != 0).then_some(number.DeviceNumber)
    }
}

/// The device of the disk with this number.
fn find(wanted: u32) -> Option<u32> {
    let mut length = 0;
    let mut list = Vec::new();
    // SAFETY: the buffer has the length given.
    unsafe {
        let class = &GUID_DEVINTERFACE_DISK;
        let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
        if CM_Get_Device_Interface_List_SizeW(&mut length, class, ptr::null(), flags) != CR_SUCCESS {
            return None;
        }
        list.resize(length as usize, 0u16);
        if CM_Get_Device_Interface_ListW(class, ptr::null(), list.as_mut_ptr(), length, flags) != CR_SUCCESS {
            return None;
        }
    }
    let mut paths = list.split(|&c| c == 0).filter(|p| !p.is_empty()).map(String::from_utf16_lossy);
    let path = paths.find(|p| number(p) == Some(wanted))?;
    let mut id = [0u16; 260];
    let mut size = size_of_val(&id) as u32;
    let (mut kind, mut device) = (0, 0);
    // SAFETY: the buffer has the size given, and the id ends with a NUL.
    unsafe {
        let (path, key) = (wide(path), &DEVPKEY_Device_InstanceId);
        let found =
            CM_Get_Device_Interface_PropertyW(path.as_ptr(), key, &mut kind, id.as_mut_ptr().cast(), &mut size, 0)
                == CR_SUCCESS
                && CM_Locate_DevNodeW(&mut device, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS;
        found.then_some(device)
    }
}

/// What is really plugged in: often the USB device that the disk belongs to.
fn removable(mut device: u32) -> Option<u32> {
    for _ in 0..4 {
        let (mut capabilities, mut size) = (0u32, 4);
        // SAFETY: the value has the size given.
        unsafe {
            let value = (&raw mut capabilities).cast();
            let result =
                CM_Get_DevNode_Registry_PropertyW(device, CM_DRP_CAPABILITIES, ptr::null_mut(), value, &mut size, 0);
            if result == CR_SUCCESS && capabilities & CM_DEVCAP_REMOVABLE != 0 {
                return Some(device);
            }
            if CM_Get_Parent(&mut device, device, 0) != CR_SUCCESS {
                break;
            }
        }
    }
    None
}

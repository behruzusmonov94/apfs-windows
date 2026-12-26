//! The icon next to the clock: shows APFS disks and what may be done with them.
//!
//! It runs without special rights. The disks are opened by the service in
//! `apfs-cli`; what needs an administrator runs `apfs auto` after Windows asked
//! the user for permission.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod eject;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod ui;
#[cfg_attr(not(windows), allow(dead_code))]
mod words;

#[cfg(windows)]
fn main() {
    tray::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This program is for Windows.");
}

//! Shows a [`vfs_core::FileSystem`] as a Windows drive.
//!
//! [`view`] holds everything that does not depend on Windows and is tested on
//! any platform; `winfsp` is the thin layer that hands it to WinFsp.

mod promises;
pub mod view;
#[cfg(windows)]
mod winfsp;

#[cfg(windows)]
pub use winfsp::{check_installed, first_free_drive, Mount};

/// Shown to users, as WinFsp's licence exception for open-source software requires.
pub const WINFSP_NOTICE: &str =
    "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos\nhttps://github.com/winfsp/winfsp";

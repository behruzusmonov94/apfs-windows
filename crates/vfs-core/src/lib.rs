//! Building blocks shared by every filesystem driver in this project.
//!
//! Nothing here knows about a specific on-disk format, so a mount layer
//! written against [`FileSystem`] works for any driver that implements it.

mod cache;
mod device;
mod error;
mod fs;
mod gpt;
pub mod winname;

pub use cache::BlockCache;
pub use device::{BlockDevice, FileDevice, Slice};
pub use error::{Error, Result};
pub use fs::{DirEntry, FileHandle, FileId, FileKind, FileSystem, Metadata, Times, WritableFileSystem};
pub use gpt::{read_partitions, Partition};

//! Read-only Apple File System driver, written from Apple's published
//! "Apple File System Reference".

mod btree;
mod bytes;
mod compress;
mod container;
mod file;
mod name;
mod volume;

#[doc(hidden)]
pub use container::fletcher64;
pub use container::{find_containers, Container, VolumeInfo, APFS_PARTITION_GUID};
pub use volume::Volume;

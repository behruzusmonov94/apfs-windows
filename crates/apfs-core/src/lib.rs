//! Read-only Apple File System driver, written from Apple's published
//! "Apple File System Reference".

mod btree;
mod bytes;
mod compress;
mod container;
mod file;
mod name;
mod space;
mod txn;
mod volume;
mod write_tree;
mod writer;

#[doc(hidden)]
pub use container::fletcher64;
pub use container::{find_containers, Container, VolumeInfo, APFS_PARTITION_GUID};
pub use volume::Volume;
pub use writer::Writer;

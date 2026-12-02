//! A Rust library for reading and building EROFS (Enhanced Read-Only File System) images.
//! All compression codecs are pure Rust; Zstd reading and writing use zrip.
//!
//! EROFS is a read-only filesystem designed for performance and space efficiency,
//! commonly used in Android and other embedded systems.
//!
//! # Features
//!
//! - **no_std support**: Uses `alloc` on supported targets
//! - **Zero-copy parsing**: Via mmap (std) or byte slices (no_std)
//! - **Multiple backends**: Memory-mapped files (std) or raw byte slices (no_std)
//! - **Image building**: With `std`, `build::Builder` accepts explicit metadata and
//!   `Read` sources. `build::AsyncBuilder` uses runtime-independent backend traits
//!   with shared layout/encoding; the optional `tokio` feature adds `backend::TokioIo`.
//!   `build::from_directory` is a Unix convenience wrapper.
//!   Images preserve metadata, inline xattrs and links, with optional Compact-index
//!   LZ4/MicroLZMA/DEFLATE/Zstd compression for regular files (`std` + the codec feature).
//! - **Multiple layouts**: Flat plain, flat inline, and chunk-based data layouts
//! - **Extended attributes**: Inline/shared entries and long name prefixes,
//!   exposed through `xattrs` / `xattrs_inode` as lossless byte maps ([`Xattrs`]).
//! - **Compressed reading**: `lz4`, `lzma` (MicroLZMA), `deflate`, and `zstd` support
//!   Full/Compact indexes, multi-block pclusters, inline tails, packed fragments,
//!   partial references, and 4/8/16/32-byte extent records. Non-default logical
//!   clusters and legacy LZ4 trailing padding are supported. Physical clusters are
//!   limited to 1 MiB encoded / 12 MiB decoded. `lzma` and `zstd` require `std`;
//!   `lz4` and `deflate` work with `no_std + alloc` on supported targets. Mapping and
//!   uncompressed extents do not require codecs. Partial references do not
//!   necessarily verify unreferenced suffix data or its checksum.
//!
//! # Examples
//!
//! ## Standard usage (with std)
//!
//! ```no_run
//! # #[cfg(feature = "std")]
//! # {
//! use std::io::Read;
//! use erofs_rs::{EroFS, backend::MmapImage};
//!
//! // SAFETY: assume the file remains immutable until the filesystem is dropped.
//! let image = unsafe { MmapImage::new_from_path("image.erofs").unwrap() };
//! let fs = EroFS::new(image).unwrap();
//!
//! // Read a file
//! let mut file = fs.open("/etc/passwd").unwrap();
//! let mut content = String::new();
//! file.read_to_string(&mut content).unwrap();
//! # }
//! ```
//!
//! ## no_std usage (with alloc)
//!
//! ```no_run
//! # extern crate alloc;
//! use erofs_rs::{EroFS, backend::SliceImage};
//!
//! // Assuming you have the EROFS image data in memory
//! let image_data: &'static [u8] = &[/* ... */];
//! let fs = EroFS::new(SliceImage::new(image_data)).unwrap();
//!
//! // List directory entries
//! for entry in fs.read_dir("/etc").unwrap() {
//!     let entry = entry.unwrap();
//!     // Process directory entry...
//! }
//! ```
#![no_std]

#[macro_use]
extern crate alloc;

#[cfg(feature = "std")]
extern crate std;

pub(crate) mod compression;
mod devices;
pub(crate) mod dirent;
pub(crate) mod filesystem;
#[cfg(feature = "lookup-cache")]
mod lookup;
pub(crate) mod metadata;
#[cfg(test)]
mod tests;
mod xattr;

pub mod r#async;
pub mod backend;
#[cfg(feature = "std")]
pub mod build;
mod error;
pub mod sync;
pub mod types;

pub use devices::DeviceInfo;
pub use dirent::DirEntry;
pub use error::*;
pub use sync::{DirCursor, EroFS, ReadDir, WalkDir, WalkDirEntry};
pub use xattr::Xattrs;

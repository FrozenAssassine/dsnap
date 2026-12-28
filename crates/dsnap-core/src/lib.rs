//! `dsnap-core` — block-level disk imaging.
//!
//! A reimplementation of the working principles of Drive Snapshot (only
//! [`sna`], which reads the images of the original, draws on an analysis of
//! that program): read a volume block by block, skip what the file system says
//! is free, compress and optionally encrypt the rest, and write it to a
//! self-describing image that can be verified, browsed and restored.
//!
//! Nothing in here knows about a user interface, and the only thing it
//! knows about disks is behind [`source::Source`] and [`source::Target`],
//! so the whole engine runs against ordinary files in tests.

pub mod backup;
pub mod codec;
pub mod crypto;
pub mod error;
pub mod exclude;
pub mod extract;
pub mod files;
pub mod format;
pub mod fsmap;
pub mod hashfile;
pub mod identity;
pub mod image;
mod layout;
pub mod livedisk;
#[cfg(unix)]
pub mod lvm;
pub mod merge;
#[cfg(any(windows, target_os = "linux"))]
pub mod mount;
pub mod partitions;
pub mod platform;
pub mod restore;
pub mod rotate;
pub mod salvage;
pub mod sna;
pub mod source;
pub mod split;
pub mod unmount;
pub mod vars;
pub mod verify;

#[cfg(windows)]
pub mod vss;
mod writer;

pub use error::{Error, Result};

/// Version of the `dsnap` tools, recorded in every image.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

//! Archive engine of DobongZip: a safe layer over the bundled 7z.dll.

pub mod archive;
pub mod codec;
mod crc;
pub mod create;
pub mod error;
pub mod extract;
mod forward;
pub mod identity;
pub mod lang;
pub mod names;
pub mod originals;
mod platform;
pub mod recycle;
pub mod sevenzip;
pub mod spans;
pub mod streams;
pub mod util;
mod zipcrypt;
pub mod zipnames;
mod zipwrite;

pub use dz_common::trf;

pub use archive::{Archive, ArchiveInfo, Item, OpenOptions};
pub use error::{Error, Result};
pub use sevenzip::use_library;
pub use streams::Control;
pub use util::{set_bundle_dir, set_cache_dir};

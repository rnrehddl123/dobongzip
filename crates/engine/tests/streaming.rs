//! Decompressing a `.tar.gz` while its files are written, with 7-Zip alone.

mod common;

fn choose_codec() {}

include!("common/streaming.rs");

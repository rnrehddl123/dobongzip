//! Decompressing a `.tar.gz` while its files are written, with the codec. See `streaming.rs`.

mod common;

fn choose_codec() {
    dz_engine::codec::use_codec(dll()).unwrap();
}

include!("common/codec.rs");
include!("common/streaming.rs");

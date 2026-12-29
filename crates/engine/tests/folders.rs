//! Whoever wants to keep everything in one place says so before anything else. This file is a program of its own, because that
//! counts for a whole program.

mod common;

use std::fs;

use common::TempDir;
use dz_engine::create::{create, CreateOptions, Kind};
use dz_engine::{util, Archive, OpenOptions};

#[test]
fn the_library_lies_where_somebody_wants_it() {
    let dir = TempDir::new("folders");
    let (cache, temp) = (dir.path("own/data/cache"), dir.path("own/temp"));
    dz_engine::set_cache_dir(cache.clone());
    util::set_temp_dir(temp.clone());
    // Only the first one counts, because the library may have been loaded already.
    dz_engine::set_cache_dir(dir.path("other"));
    assert!(!cache.exists() && !temp.exists());

    fs::write(dir.path("a.txt"), "content").unwrap();
    let archive = dir.path("a.7z");
    create(&[dir.path("a.txt")], &CreateOptions::new(archive.clone(), Kind::SevenZip), &Default::default()).unwrap();
    assert_eq!(Archive::open(&archive, &OpenOptions::default()).unwrap().info.items.len(), 1);
    let names: Vec<_> = fs::read_dir(&cache).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert!(names.len() == 1 && names[0].starts_with("7z-") && names[0].ends_with(".dll"), "{names:?}");
    // Nothing temporary was needed, and nobody has looked anywhere else.
    assert!(!temp.exists() && !dir.path("other").exists());
}

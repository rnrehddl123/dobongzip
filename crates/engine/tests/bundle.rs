//! A portable copy that is opened for the first time on a drive that cannot be written to. This file is a program of its own, because
//! what is said before anything else counts for a whole program.

mod common;

use std::fs;
use std::path::Path;

use common::TempDir;
use dz_engine::create::{create, test, CreateOptions, Kind};
use dz_engine::{util, Archive, OpenOptions};

#[test]
fn archives_can_be_opened_without_writing_the_library() {
    let dir = TempDir::new("bundle");
    // Nobody can delete a library that is loaded, so this one stays where everything else is that was built.
    let bundle = Path::new(env!("CARGO_TARGET_TMPDIR")).join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    let library = bundle.join("7z.dll");
    let expected = fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join("7z.dll")).unwrap();
    if fs::read(&library).ok().as_ref() != Some(&expected) {
        fs::write(&library, &expected).unwrap();
    }
    // Neither of these can ever be made below a file.
    fs::write(dir.path("a.txt"), "content").unwrap();
    dz_engine::set_bundle_dir(bundle);
    dz_engine::set_cache_dir(dir.path("a.txt/data/cache"));
    util::set_temp_dir(dir.path("a.txt/temp"));

    for kind in [Kind::Zip, Kind::SevenZip] {
        let archive = dir.path(&format!("a.{}", kind.extension()));
        create(&[dir.path("a.txt")], &CreateOptions::new(archive.clone(), kind), &Default::default()).unwrap();
        let opened = Archive::open(&archive, &OpenOptions::default()).unwrap();
        assert_eq!((opened.info.items.len(), test(&opened, &Default::default())), (1, Ok(vec![])));
    }
    // It is the one from there.
    assert!(fs::remove_file(&library).is_err());
}
//! RAR archives cannot be created here, so these tests use samples from libarchive.

mod common;

use std::path::PathBuf;

use common::*;
use dz_engine::extract::ExtractOptions;
use dz_engine::Error;

fn sample(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("data").join(name)
}

#[test]
fn hidden_names_need_the_password() {
    for name in ["rar5-hidden-names.rar", "rar4-hidden-names.rar"] {
        let dir = TempDir::new("rar-hidden");
        assert_eq!(open(&sample(name)).err(), Some(Error::PasswordRequired), "{name}");
        assert_eq!(open_with(&sample(name), "wrong").err(), Some(Error::WrongPassword), "{name}");
        let archive = open_with(&sample(name), "password").unwrap();
        assert!(archive.info.headers_encrypted);
        let outcome = run(&archive, &ExtractOptions::smart(&dir.0)).unwrap();
        assert!(outcome.is_complete(), "{name}: {outcome:?}");
        assert_eq!(list_files(&outcome.output), ["a.txt", "b.txt", "c.txt", "d.txt"], "{name}");
    }
}

#[test]
fn wrong_password_leaves_nothing_behind() {
    let dir = TempDir::new("rar-wrong");
    let mut archive = open(&sample("rar4-partly-encrypted.rar")).unwrap();
    assert!(archive.info.encrypted && !archive.info.headers_encrypted);
    assert!(!archive.unlock("wrong", &Default::default()).unwrap());
    assert_eq!(run(&archive, &ExtractOptions::smart(&dir.0)).unwrap_err(), Error::PasswordRequired);
    let archive = open_with(&sample("rar4-partly-encrypted.rar"), "wrong").unwrap();
    assert_eq!(run(&archive, &ExtractOptions::smart(&dir.0)).unwrap_err(), Error::WrongPassword);
    assert!(dir.files().is_empty());
}

#[test]
fn volumes_open_from_any_part() {
    let dir = TempDir::new("rar-volumes");
    for part in 1..=4 {
        std::fs::copy(sample(&format!("volumes.part0{part}.rar")), dir.path(&format!("v.part0{part}.rar"))).unwrap();
    }
    let archive = open(&dir.path("v.part03.rar")).unwrap();
    assert_eq!(dz_engine::create::test(&archive, &Default::default()).unwrap(), []);
    assert_eq!(archive.info.path, dir.path("v.part01.rar"));
    assert_eq!(archive.info.volumes.len(), 4);
    assert!(archive.info.solid);
    let outcome = run(&archive, &ExtractOptions::smart(&dir.path("out"))).unwrap();
    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!(outcome.output, dir.path("out").join("v"));
    assert_eq!(outcome.files, 9);

    std::fs::remove_file(dir.path("v.part04.rar")).unwrap();
    let archive = open(&dir.path("v.part01.rar")).unwrap();
    assert_eq!(archive.info.missing_volume.as_deref(), Some("v.part04.rar"));
    let outcome = run(&archive, &ExtractOptions::smart(&dir.path("out2")));
    assert!(outcome.is_err() || !outcome.as_ref().unwrap().is_complete(), "{outcome:?}");
}

#[test]
fn links_and_names() {
    let dir = TempDir::new("rar-links");
    let outcome = run(&open(&sample("rar5-links.rar")).unwrap(), &ExtractOptions::smart(&dir.0)).unwrap();
    assert_eq!(outcome.files, 2);
    assert_eq!(outcome.skipped.len(), 1); // a link to a folder
    let outcome = run(&open(&sample("rar4-unicode.rar")).unwrap(), &ExtractOptions::smart(&dir.0)).unwrap();
    assert!(outcome.output.join("表だよ/漢字長いファイル名long-filename-in-漢字.txt").is_file());
}

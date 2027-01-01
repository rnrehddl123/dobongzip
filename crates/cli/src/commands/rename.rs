//! `dz rename`: another name for something in a ZIP or 7z archive.

use dz_engine::create::{rename, rename_problem, Entry};
use dz_engine::lang::tr;
use dz_engine::names::name_problem;
use dz_engine::{trf, ArchiveInfo};

use super::{progress_of, with_left};
use crate::args::Args;
use crate::failure::{self, Failure};
use crate::json::{printable, Json};
use crate::output::{Output, Reply};
use crate::{console, fields, opening, paths};

pub fn run(args: &Args, output: &Output) -> Result<Reply, Failure> {
    let (old, name) = (args.place(1), args.place(2));
    let invalid = |why: &str| Failure::new(failure::INVALID_NAME, format!("{why}.\n{name}"));
    if name.contains(['/', '\\']) {
        return Err(invalid(tr("새 이름은 경로가 아니라 이름이어야 합니다", "The new name has to be a name and not a path")).hint(tr("다른 폴더로 옮길 수는 없습니다.", "Entries cannot be moved to another folder.")));
    }
    if let Some(why) = name_problem(&name) {
        return Err(invalid(why.get()));
    }
    let password = opening::password(args)?;
    let control = console::control();
    let archive = opening::open(args, password, &control)?;
    let info = archive.info.clone();
    check_archive(&info)?;

    let found = paths::find(&info, &old)?;
    let only_one = tr("이 가운데 하나만 바꿀 수는 없습니다.", "There is no way to rename only one of them.");
    // If a file and a folder have the same path, a "/" at the end means the folder.
    let (entry, path, count) = match (&found.files[..], found.folders.iter().next()) {
        ([file], _) => (Entry::File(file.index), file.path.clone(), 1),
        ([], Some(folder)) if found.folders.len() == 1 => (Entry::Folder(folder.clone()), folder.clone(), found.inside.len()),
        ([], _) => return Err(paths::ambiguous(&old, found.folders.iter().map(|folder| Json::from(folder.as_str())).collect(), only_one)),
        (files, _) => return Err(paths::ambiguous(&old, files.iter().map(|file| Json::from(file.path.as_str())).collect(), only_one)),
    };
    let (parent, old_name) = path.rsplit_once('/').map_or(("", path.as_str()), |(parent, name)| (&path[..parent.len() + 1], name));
    let new_path = format!("{parent}{name}");
    if let Some(why) = rename_problem(&info, &entry, &name) {
        return Err(Failure::new(failure::NAME_TAKEN, format!("{}.\n{new_path}", why.get())).with("path", new_path.as_str()));
    }
    let is_changed = old_name != name;
    let is_dir = matches!(entry, Entry::Folder(_));
    let is_dry = args.has("--dry-run");
    if is_changed && !is_dry {
        let progress = progress_of(&control);
        output.watch("rename", &progress, || rename(archive, &entry, &name, &progress)).map_err(|e| with_left(e.into(), &progress))?;
    }
    let (from, to) = (printable(&path), printable(&new_path));
    output.done(&match (is_changed, is_dry) {
        (false, _) => trf!("이미 그 이름입니다: {from}", "It has that name already: {from}"),
        (true, true) => trf!("바꿀 이름: {from} -> {to}", "Would rename: {from} -> {to}"),
        (true, false) => trf!("바꾼 이름: {from} -> {to}", "Renamed: {from} -> {to}"),
    });
    Ok(fields! {
        "archive" => &info.path,
        "dry_run" => is_dry,
        "old_path" => path.as_str(),
        "new_path" => new_path,
        "is_dir" => is_dir,
        "entries" => count,
        "changed" => is_changed && !is_dry,
    }
    .into())
}

/// The engine would refuse these as well, but only after some work, and without saying which kind of problem it is.
fn check_archive(info: &ArchiveInfo) -> Result<(), Failure> {
    if !matches!(info.format.as_str(), "zip" | "7z") {
        return Err(Failure::new(failure::UNSUPPORTED_FORMAT, trf!("ZIP과 7z만 바꿀 수 있습니다. 이 압축파일은 {}입니다.", "Only ZIP and 7z archives can be changed. This one is {}.", info.format)).with("format", info.format.as_str()));
    }
    let refused = |why: &str| Err(Failure::new(failure::NOT_CHANGEABLE, why));
    if info.is_split() {
        return refused(tr("분할 압축파일은 바꿀 수 없습니다.", "Split archives cannot be changed."));
    }
    if info.damaged || info.missing_volume.is_some() {
        return refused(tr("손상된 압축파일은 바꿀 수 없습니다.", "Damaged archives cannot be changed."));
    }
    if info.path.metadata().is_ok_and(|meta| meta.permissions().readonly()) {
        return refused(tr("읽기 전용 파일입니다.", "The file is read-only."));
    }
    Ok(())
}

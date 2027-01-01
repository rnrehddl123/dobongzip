//! `dz extract`: an archive to the disk. What is there already stays as it is, unless somebody says something else, and the archive is only
//! deleted if there really is nothing in it any more that is not on the disk.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dz_engine::extract::{check_conflicts, extract, preview, Conflict, ExtractOptions, Layout, Outcome, Problem, Selection};
use dz_engine::lang::tr;
use dz_engine::names::{exists, is_junk, safe_components};
use dz_engine::originals::{delete_same, recycle_same_only};
use dz_engine::util::{format_size, free_space, is_remote, unique_id};
use dz_engine::{trf, Archive, ArchiveInfo, Control, Error, Item};

use super::{add_problems, files, left_behind, note_problems, progress_of, with_left};
use crate::args::Args;
use crate::failure::{self, add_capped, problem_json, Failure};
use crate::json::{printable, Fields, Json};
use crate::output::{Mode, Output, Reply};
use crate::paths::{self, Pattern};
use crate::{console, fields, opening};

/// What to do about something that is there already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    Fail,
    Skip,
    Overwrite,
    Rename,
}

/// The flag after which the archive does not go to the Recycle Bin.
const FOR_GOOD: &str = "--delete-archive";

pub fn run(args: &Args, output: &Output) -> Result<Reply, Failure> {
    args.forbid_both("--delete-archive", "--recycle-archive")?;
    let removal = [FOR_GOOD, "--recycle-archive"].into_iter().find(|flag| args.has(flag));
    if let (Some(removal), true) = (removal, args.has("--glob") || args.has("--entry")) {
        return Err(Failure::usage(trf!("일부만 풀 때는 {removal}를 쓸 수 없습니다.", "{removal} cannot be used when only a part of the archive is extracted.")));
    }
    let policy = match args.text("--on-conflict").as_deref() {
        Some("skip") => Policy::Skip,
        Some("overwrite") => Policy::Overwrite,
        Some("rename") => Policy::Rename,
        _ => Policy::Fail,
    };
    let layout = match args.text("--layout").as_deref() {
        Some("flat") => Layout::Flat,
        Some("subfolder") => Layout::Folder,
        _ => Layout::Smart,
    };
    let password = opening::password(args)?;
    let destination = opening::absolute(&args.path("--output").unwrap_or_default())?;
    let control = console::control();
    let mut archive = opening::open(args, password, &control)?;
    let info = archive.info.clone();
    let indices = select(args, &info)?;
    opening::unlock(&mut archive, &control, |item| indices.as_ref().is_none_or(|indices| indices.contains(&item.index)))?;
    if let (Some(volume), None) = (&info.missing_volume, &indices) {
        let hint = tr("모든 분할 파일을 같은 폴더에 두세요. 그래도 있는 것만이라도 풀려면 --glob \"*\"를 주세요.", "Put all volumes into the same folder. To get what is there anyway, pass --glob \"*\".");
        return Err(Failure::from(Error::MissingVolume(volume.clone())).hint(hint));
    }

    let options = ExtractOptions { layout, selection: indices.map(|indices| Selection { indices, base: String::new() }), without_junk: args.has("--skip-junk"), ..ExtractOptions::smart(&destination) };
    let plan = settle(&info, options, policy);
    let is_dry = args.has("--dry-run");
    let mut fields = fields! { "archive" => &info.path, "dry_run" => is_dry, "output" => &plan.output };
    let conflict = plan.is_stopped.then(|| {
        let first = plan.conflicts.first().unwrap_or(&plan.output).display();
        let hint = tr("--on-conflict skip, overwrite, rename 가운데 하나를 주거나 다른 폴더에 푸세요.", "Pass --on-conflict skip, overwrite or rename, or extract to another folder.");
        Failure::new(failure::CONFLICT, trf!("이미 있는 것과 겹쳐서 아무것도 풀지 않았습니다: {first}", "Nothing was extracted, because something is there already: {first}")).hint(hint)
    });
    if is_dry || conflict.is_some() {
        plan.conflicts.iter().skip(1).take(19).for_each(|path| output.note(&printable(&path.to_string_lossy())));
    }
    if is_dry {
        return Ok(rehearse(&info, &plan, policy, fields, conflict, removal, output));
    }
    if conflict.is_some() {
        add_conflicts(&mut fields, &plan.conflicts);
        return Ok(Reply { fields, failure: conflict });
    }

    let progress = progress_of(&control);
    let outcome = output.watch("extract", &progress, || extract(&archive, &plan.options, &progress)).map_err(|e| with_left(e.into(), &progress))?;
    let mut defects = info.defects();
    if outcome.has_more && !info.has_more {
        defects.push(info.more_behind());
    }
    // In none of these cases, what is on the disk is the same as what is in the archive.
    let failures: Vec<&Problem> = outcome.failures.iter().chain(&outcome.skipped).chain(&outcome.unsure).collect();
    fields.retain(|(name, _)| *name != "output");
    fields.extend(fields! { "output" => &outcome.output, "files" => outcome.files, "bytes" => outcome.bytes });
    tell_places(&info, &outcome, &mut fields, output);
    add_capped(&mut fields, ["failures", "failures_total", "failures_truncated"], failures.iter().map(|problem| problem_json(problem)));
    add_capped(&mut fields, ["kept", "kept_total", "kept_truncated"], outcome.kept.iter().map(problem_json));
    add_problems(&mut fields, "defects", &defects);
    add_problems(&mut fields, "left_behind", &left_behind(&progress));
    if outcome.left_out {
        warn_left_out(output);
    }

    output.done(&trf!("풀었습니다: {} ({}, {})", "Extracted to {} ({}, {})", printable(&outcome.output.to_string_lossy()), files(outcome.files), format_size(outcome.bytes)));
    note_problems(output, failures.iter().copied());
    note_problems(output, outcome.kept.iter());
    note_problems(output, defects.iter());
    let partial = (!failures.is_empty() || !defects.is_empty()).then(|| {
        let first = failures.first().copied().or(defects.first()).map_or(String::new(), |problem| format!("{}: {}", problem.path, problem.reason));
        Failure::new(failure::PARTIAL, trf!("전부 이상 없이 풀지는 못했습니다. {first}", "Not everything came out right. {first}"))
    });
    let (mut kept, mut removed, mut reason) = (None, None, None);
    if let Some(removal) = removal {
        let is_for_good = removal == FOR_GOOD;
        match remove(archive, &outcome, partial.is_some(), is_for_good, &control) {
            Ok(()) => {
                output.done(if is_for_good { tr("압축파일을 지웠습니다.", "The archive was deleted.") } else { tr("압축파일을 휴지통으로 보냈습니다.", "The archive was moved to the Recycle Bin.") });
                removed = Some(if is_for_good { "deleted" } else { "recycled" });
            }
            Err(why) => {
                kept = Some(Failure::new(failure::ARCHIVE_KEPT, trf!("다 풀었지만 압축파일은 지우지 않았습니다: {why}", "Everything was extracted, but the archive was not deleted: {why}")));
                reason = Some(why);
            }
        }
    }
    fields.extend(fields! { "archive_removed" => removed, "archive_kept_reason" => reason });
    Ok(Reply { fields, failure: partial.or(kept) })
}

fn warn_left_out(output: &Output) {
    output.warn(tr("정크 폴더 안에 정크가 아닌 것이 있어서 풀지 않습니다. --skip-junk 없이 풀면 나옵니다.", "Something in a junk folder is no junk, and it is left out. Extract without --skip-junk to get it."));
}

// ---- what to extract ----

/// The numbers of what is wanted, or nothing if that is everything.
fn select(args: &Args, info: &ArchiveInfo) -> Result<Option<HashSet<u32>>, Failure> {
    let (patterns, entries): (Vec<String>, Vec<String>) = (args.all("--glob").collect(), args.all("--entry").collect());
    if patterns.is_empty() && entries.is_empty() {
        return Ok(None);
    }
    let mut indices = HashSet::new();
    for entry in &entries {
        let found = paths::find(info, entry)?;
        indices.extend(found.files.iter().chain(&found.inside).map(|item| item.index));
    }
    if !patterns.is_empty() {
        let fitting: Vec<Pattern> = patterns.iter().map(|text| Pattern::new(text, false)).collect();
        // Whether a folder fits is asked only once. Everything in it comes along.
        let mut folders: HashMap<&str, bool> = HashMap::new();
        let before = indices.len();
        for item in &info.items {
            let path = item.path.trim_end_matches('/');
            let mut above = path.match_indices('/').map(|(at, _)| &path[..at]).filter(|folder| !folder.is_empty());
            let fits = |path: &str| fitting.iter().any(|pattern| pattern.fits(path));
            if fits(path) || above.any(|folder| *folders.entry(folder).or_insert_with(|| fits(folder))) {
                indices.insert(item.index);
            }
        }
        if indices.len() == before && entries.is_empty() {
            let patterns = patterns.join(", ");
            return Err(Failure::new(failure::ENTRY_NOT_FOUND, trf!("맞는 항목이 없습니다: {patterns}", "No entry fits {patterns}")).hint(tr("dz list --glob으로 먼저 확인할 수 있습니다.", "Run dz list --glob to try a pattern first.")));
        }
    }
    Ok(Some(indices))
}

// ---- where to ----

struct Plan {
    options: ExtractOptions,
    /// The folder or file that will be there.
    output: PathBuf,
    conflicts: Vec<PathBuf>,
    /// Nothing may be extracted.
    is_stopped: bool,
}

/// Decides what goes where. The engine would take a new name for a folder that is there already, so what somebody else wants to happen then
/// has to be known before.
fn settle(info: &ArchiveInfo, mut options: ExtractOptions, policy: Policy) -> Plan {
    let destination = options.destination.clone();
    options.conflict = match policy {
        Policy::Skip => Conflict::Skip,
        Policy::Overwrite => Conflict::Overwrite,
        // Nothing should be there then. If something has just come, it stays.
        Policy::Fail | Policy::Rename => Conflict::KeepBoth,
    };
    let stop = |options: ExtractOptions, output: PathBuf| Plan { options, conflicts: vec![output.clone()], output, is_stopped: true };
    // A file is where the folder should be, or one that it is in.
    if let Some(file) = destination.ancestors().find(|place| exists(place)).filter(|place| !place.is_dir()) {
        return stop(options, file.to_path_buf());
    }
    if options.layout != Layout::Flat {
        // What it would be if nothing was there. Nobody has this folder.
        let nowhere = ExtractOptions { destination: destination.join(format!("~dz-{}", unique_id())), ..options.clone() };
        let (place, is_file) = preview(info, &nowhere);
        let Some(name) = place.strip_prefix(&nowhere.destination).ok().filter(|name| !name.as_os_str().is_empty()) else {
            return Plan { output: preview(info, &options).0, options, conflicts: Vec::new(), is_stopped: false };
        };
        let wanted = destination.join(name);
        let is_there = exists(&wanted);
        if !is_there || policy == Policy::Rename {
            return Plan { output: preview(info, &options).0, options, conflicts: if is_there { vec![wanted] } else { Vec::new() }, is_stopped: false };
        }
        if policy == Policy::Fail || !is_file && !wanted.is_dir() {
            return stop(options, wanted);
        }
        // Into the folder that is there. Some archives bring it themselves.
        if !is_file && !brings(info, &nowhere) {
            options.destination = wanted;
        }
        options.layout = Layout::Flat;
    }
    let found = check_conflicts(info, &options);
    let Blocked { files: blocking, folders } = find_blocked(info, &options);
    let is_stopped = !blocking.is_empty() || match policy {
        Policy::Fail => !found.files.is_empty() || !folders.is_empty(),
        // Nobody wants to lose a whole folder for a file.
        Policy::Overwrite => !folders.is_empty(),
        Policy::Skip | Policy::Rename => false,
    };
    options.known = found.known;
    let mut conflicts: Vec<PathBuf> = blocking.into_iter().chain(folders).chain(found.files).collect();
    conflicts.dedup();
    Plan { output: preview(info, &options).0, options, conflicts, is_stopped }
}

/// Whether everything in the archive is in a folder with its name already, so that the engine puts no other one around it. That decides by the same
/// rules (`root_is_only_folder` in its `make_plan`).
fn brings(info: &ArchiveInfo, nowhere: &ExtractOptions) -> bool {
    let base = info.base_name().to_lowercase();
    let items = wanted_items(info, nowhere);
    // A file with the name of the folder is not in it.
    let is_inside = |(item, parts): &(&Item, Vec<String>)| parts[0].to_lowercase() == base && (parts.len() > 1 || item.is_dir);
    nowhere.layout == Layout::Smart && !items.is_empty() && items.iter().all(is_inside)
}

/// What gets extracted, by its names on the disk. The engine decides the same by itself. Only in a few rare cases it looks into the files
/// to tell whether something is junk.
fn wanted_items<'a>(info: &'a ArchiveInfo, options: &ExtractOptions) -> Vec<(&'a Item, Vec<String>)> {
    wanted_and_left_out(info, options).0
}

/// Also whether something stays in the archive that is no junk, only because it is in a folder of junk.
fn wanted_and_left_out<'a>(info: &'a ArchiveInfo, options: &ExtractOptions) -> (Vec<(&'a Item, Vec<String>)>, bool) {
    let is_selected = |item: &&Item| options.selection.as_ref().is_none_or(|selection| selection.indices.contains(&item.index));
    let mut items: Vec<_> = info.items.iter().filter(is_selected).map(|item| (item, safe_components(&item.path))).filter(|(_, parts)| !parts.is_empty()).collect();
    let is_rest = |parts: &[String]| parts.iter().any(|part| is_junk(part));
    let mut is_left_out = false;
    if options.without_junk && !items.iter().all(|(_, parts)| is_rest(parts)) {
        is_left_out = items.iter().any(|(item, parts)| is_rest(parts) && !item.is_dir && !is_junk(&parts[parts.len() - 1]));
        items.retain(|(_, parts)| !is_rest(parts));
    }
    (items, is_left_out)
}

/// Something that cannot be replaced, because it is of another kind.
#[derive(Default)]
struct Blocked {
    /// Where a folder has to be.
    files: Vec<PathBuf>,
    /// Where a file has to be.
    folders: Vec<PathBuf>,
}

fn find_blocked(info: &ArchiveInfo, options: &ExtractOptions) -> Blocked {
    let mut blocked = Blocked::default();
    if !options.destination.is_dir() {
        return blocked;
    }
    // Whether it is a folder, if there is anything.
    let mut known: HashMap<PathBuf, Option<bool>> = HashMap::new();
    for (item, parts) in wanted_items(info, options) {
        let mut path = options.destination.clone();
        for (at, part) in parts.iter().enumerate() {
            path.push(part);
            let has_to_be_file = !item.is_dir && at + 1 == parts.len();
            let is_new = !known.contains_key(&path);
            let is_folder = *known.entry(path.clone()).or_insert_with(|| path.metadata().ok().map(|meta| meta.is_dir()));
            let list = match is_folder {
                Some(true) if has_to_be_file => &mut blocked.folders,
                Some(false) if !has_to_be_file => &mut blocked.files,
                Some(true) => continue,
                _ => break,
            };
            if is_new {
                list.push(path.clone());
            }
            break;
        }
    }
    blocked
}

fn add_conflicts(fields: &mut Fields, conflicts: &[PathBuf]) {
    add_capped(fields, ["conflicts", "conflicts_total", "conflicts_truncated"], conflicts.iter().map(Json::from));
}

/// What would happen, without doing it.
fn rehearse(info: &ArchiveInfo, plan: &Plan, policy: Policy, mut fields: Fields, conflict: Option<Failure>, removal: Option<&str>, output: &Output) -> Reply {
    let (items, is_left_out) = wanted_and_left_out(info, &plan.options);
    let there: HashSet<&Path> = plan.conflicts.iter().map(PathBuf::as_path).filter(|_| policy == Policy::Skip).collect();
    let stays = |parts: &[String]| !there.is_empty() && there.contains(parts.iter().fold(plan.options.destination.clone(), |path, part| path.join(part)).as_path());
    let wanted: Vec<&Item> = items.iter().filter(|(item, parts)| !item.is_dir && !stays(parts)).map(|(item, _)| *item).collect();
    let bytes = wanted.iter().filter_map(|item| item.size).fold(0, u64::saturating_add);
    let free = free_space(&plan.options.destination);
    fields.extend(fields! { "files" => wanted.len(), "dirs" => items.iter().filter(|(item, _)| item.is_dir).count(), "bytes" => bytes, "free_bytes" => free });
    add_conflicts(&mut fields, &plan.conflicts);
    let defects = info.defects();
    add_problems(&mut fields, "defects", &defects);
    // Files that are there already stay in the archive only.
    let is_complete = defects.is_empty() && !is_left_out && (policy != Policy::Skip || plan.conflicts.is_empty());
    let kept = removal.filter(|_| conflict.is_none()).and_then(|removal| why_kept(info, is_complete, wanted.len() as u64, removal == FOR_GOOD));
    if removal.is_some() {
        fields.push(("archive_kept_reason", kept.into()));
    }
    if is_left_out {
        warn_left_out(output);
    }
    output.done(&trf!("풀 곳: {} ({}, {})", "Would extract to {} ({}, {})", printable(&plan.output.to_string_lossy()), files(wanted.len() as u64), format_size(bytes)));
    let too_much = || free.filter(|free| *free < bytes).map(|free| Error::NoSpace { needed: bytes, free }.into());
    let would_stay = || kept.map(|why| Failure::new(failure::ARCHIVE_KEPT, trf!("풀 수는 있지만 압축파일은 지우지 않게 됩니다: {why}", "It can be extracted, but the archive would not be deleted: {why}")));
    Reply { fields, failure: conflict.or_else(too_much).or_else(would_stay) }
}

// ---- afterwards ----

/// Says where everything is now. The names can differ from those in the archive.
fn tell_places(info: &ArchiveInfo, outcome: &Outcome, fields: &mut Fields, output: &Output) {
    let mut placed: Vec<(&str, u32, &Path)> = Vec::with_capacity(outcome.placed.len());
    placed.extend(info.items.iter().filter_map(|item| Some((item.path.as_str(), item.index, outcome.placed.get(&item.index)?.as_path()))));
    let about = |(entry, index, path): &(&str, u32, &Path)| fields! { "index" => *index, "entry" => *entry, "path" => *path };
    if output.mode == Mode::Ndjson {
        let _ = placed.iter().all(|place| output.event("entry", about(place)));
        fields.push(("extracted_total", placed.len().into()));
    } else {
        add_capped(fields, ["extracted", "extracted_total", "extracted_truncated"], placed.iter().map(|place| about(place).into()));
    }
}

/// Why an archive is not deleted, as far as that is known without touching it. A rehearsal knows all of this as well.
fn why_kept(info: &ArchiveInfo, is_complete: bool, files: u64, is_for_good: bool) -> Option<&'static str> {
    if !is_complete {
        Some(tr("전부 이상 없이 풀지는 못함", "not everything came out right"))
    } else if files == 0 {
        Some(tr("푼 파일이 없음", "no file was extracted"))
    } else if info.volumes_unsure {
        Some(tr("분할 파일들이 정말 한 압축파일인지 확실하지 않음", "it is not certain that all of its volumes belong together"))
    } else if !is_for_good && info.volumes.iter().any(|volume| is_remote(volume)) {
        Some(tr("네트워크 드라이브에는 휴지통이 없음", "there is no Recycle Bin on a network drive"))
    } else {
        None
    }
}

/// Deletes the archive if nobody can miss it. Otherwise it says why not.
fn remove(archive: Archive, outcome: &Outcome, is_partial: bool, is_for_good: bool, control: &Arc<Control>) -> Result<(), String> {
    let info = archive.info.clone();
    if let Some(why) = why_kept(&info, !is_partial && outcome.is_complete(), outcome.files, is_for_good) {
        return Err(why.to_string());
    }
    let describe = |problem: Option<&Problem>| problem.map_or(String::new(), |problem| format!("{}: {}", problem.path, problem.reason));
    // As long as this is there, nobody can change what was extracted.
    let _held = outcome.hold().map_err(|problems| describe(problems.first()))?;
    let Some(_sealed) = control.seal() else { return Err(tr("취소함", "it was cancelled").to_string()) };
    let volumes = info.known_volumes();
    // It is open until then.
    drop(archive);
    // Windows must not ask whether to delete it for good, because here is nobody to answer.
    let result = if is_for_good { delete_same(&volumes, true, None) } else { recycle_same_only(&volumes) };
    result.map_err(|e| e.to_string())
}

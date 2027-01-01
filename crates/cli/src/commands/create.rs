//! `dz create`: a new archive. An existing one is only replaced if somebody asks for it, and not before the new one is complete.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use dz_engine::create::{create, password_problem, verify_created, CreateOptions, Created, Kind, Level, PasswordProblem};
use dz_engine::extract::Problem;
use dz_engine::identity::{remove_same, Identity};
use dz_engine::lang::tr;
use dz_engine::names::{exists, extension, VolumeKind, VolumeSet};
use dz_engine::util::{format_size, rename_new, unique_id};
use dz_engine::{trf, Archive, Control, Error, OpenOptions};

use super::{add_problems, files, left_behind, note_problems, progress_of, with_left, with_problems};
use crate::args::Args;
use crate::failure::{self, add_capped, problem_json, Failure};
use crate::json::{printable, Fields, Json};
use crate::output::{Output, Reply};
use crate::{console, fields, opening};

/// Smaller volumes would only make thousands of files.
const LEAST_VOLUME: u64 = 64 << 10;
const MOST_THREADS: u64 = 256;

/// Files that are there already, and which ones those are.
type Known = Vec<(PathBuf, Option<Identity>)>;

pub fn run(args: &Args, output: &Output) -> Result<Reply, Failure> {
    let target = opening::absolute(args.place_path(0))?;
    let (kind, level) = (kind_of(args, &target)?, level_of(args));
    let password = opening::password(args)?;
    check_password(args, kind, password.as_deref())?;
    let volume_size = args.number("--split");
    if volume_size.is_some_and(|size| size < LEAST_VOLUME) {
        return Err(Failure::usage(trf!("--split은 {} 이상이어야 합니다.", "--split has to be at least {}.", format_size(LEAST_VOLUME))));
    }
    let threads = args.number("--threads").filter(|threads| *threads > 0).map(|threads| threads.min(MOST_THREADS) as u32);
    let inputs = args.places_from(1).map(existing).collect::<Result<Vec<_>, _>>()?;
    let folder = target.parent().filter(|_| target.file_name().is_some()).ok_or_else(|| Failure::usage(tr("만들 압축파일의 이름이 없습니다.", "The archive to create has no name.")))?;
    if !folder.is_dir() {
        let message = trf!("압축파일을 만들 폴더가 없습니다.\n{}", "There is no such folder for the archive.\n{}", folder.display());
        return Err(Failure::new(failure::FILE_NOT_FOUND, message).hint(tr("먼저 폴더를 만드세요.", "Create the folder first.")).with("path", folder));
    }

    let control = console::control();
    let is_dry = args.has("--dry-run");
    let There { old, old_volumes, doubt } = look(&target, volume_size.is_some(), args.has("--overwrite"), password.as_deref(), &control)?;
    let all_old = [&old[..], &old_volumes].concat();
    let taken = check_taken(args, &target, &all_old, &inputs).or(doubt);
    if let (false, Some(failure)) = (is_dry, &taken) {
        return Err(failure.clone());
    }
    let level_name = args.text("--level");
    let fields = fields! {
        "dry_run" => is_dry,
        "format" => kind.extension(),
        "level" => level_name,
        "encrypted" => password.is_some(),
        "split_bytes" => volume_size,
    };
    if is_dry {
        return Ok(rehearse(&inputs, &target, !all_old.is_empty(), fields, taken, output));
    }

    let progress = progress_of(&control);
    // The new one gets its name when the old one has to go, and that is only if everything else has worked. Only then it is known as well how many
    // volumes there are, and whether something is in the way of one of them.
    let is_aside = !all_old.is_empty() || volume_size.is_some();
    let place = if is_aside { folder.join(format!("~dz-{}.tmp", unique_id())) } else { target.clone() };
    let options = CreateOptions { level, threads, weak_encryption: args.has("--weak-encryption"), password: password.clone(), volume_size, ..CreateOptions::new(place, kind) };
    let mut created = output.watch("create", &progress, || create(&inputs, &options, &progress)).map_err(|e| with_left(e.into(), &progress))?;
    let own: Known = created.volumes.iter().map(|volume| (volume.clone(), Identity::of(volume).ok())).collect();

    // For an error after which nothing of the new one stays.
    let give_up = |failure: Failure| abandon(failure, &own, left_behind(&progress));
    let old = if is_aside { make_way(&target, own.len(), old, old_volumes).map_err(give_up)? } else { Vec::new() };
    let mut problems = Vec::new();
    if args.has("--verify") {
        problems = output.watch("verify", &progress, || verify_created(&created, password, &progress)).map_err(|e| give_up(e.into()))?;
    }
    let mut left = left_behind(&progress);
    let mut refusal = None;
    if is_aside {
        // A link that is not in there is no reason to keep an old archive for ever.
        let is_link = |problem: &&Problem| fs::symlink_metadata(&problem.path).is_ok_and(|meta| meta.file_type().is_symlink());
        let wrong = created.failures.iter().find(|problem| !is_link(problem)).or(created.changed.first().map(|changed| &changed.problem)).or(problems.first());
        let replaced = match wrong.filter(|_| !old.is_empty()) {
            Some(problem) => Err((Error::Other(format!("{}: {}", problem.path, problem.reason)), Vec::new())),
            None => replace(&mut created, &own, &old, &target, &control),
        };
        match replaced {
            Ok(stays) => left.extend(stays),
            Err((why, stays)) => {
                left.extend(stays);
                // Then there is nothing to tell about but what could not be cleaned up.
                if why == Error::Cancelled || old.is_empty() {
                    return Err(abandon(why.into(), &own, left));
                }
                left.extend(discard(&own));
                refusal = Some(why.to_string());
            }
        }
    }
    Ok(report(output, fields, &created, problems, left, refusal, &target, !old.is_empty(), args.has("--verify")))
}

// ---- what is asked for ----

fn kind_of(args: &Args, target: &Path) -> Result<Kind, Failure> {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    match args.text("--format").unwrap_or_else(|| extension(&name)).as_str() {
        "zip" | "cbz" => Ok(Kind::Zip),
        "7z" | "cb7" => Ok(Kind::SevenZip),
        _ => Err(Failure::usage(trf!("{name}만으로는 형식을 알 수 없습니다.", "The name {name} does not tell the format.")).hint(tr("이름을 .zip이나 .7z로 끝내거나 --format을 주세요.", "End the name with .zip or .7z, or pass --format."))),
    }
}

fn level_of(args: &Args) -> Level {
    match args.text("--level").as_deref() {
        Some("store") => Level::Store,
        Some("fast") => Level::Fast,
        Some("normal") => Level::Normal,
        Some("high") => Level::High,
        Some("best") => Level::Best,
        _ => Level::Auto,
    }
}

fn check_password(args: &Args, kind: Kind, password: Option<&str>) -> Result<(), Failure> {
    if args.has("--weak-encryption") && (kind != Kind::Zip || password.is_none()) {
        return Err(Failure::usage(tr("--weak-encryption은 암호를 건 ZIP에만 쓸 수 있습니다.", "--weak-encryption is only for ZIP archives with a password.")));
    }
    let problem = password.and_then(|password| password_problem(kind, password)).map(|problem| match problem {
        PasswordProblem::Characters => tr("ZIP의 암호에는 영문자, 숫자, 기호만 쓸 수 있습니다.", "The password of a ZIP archive can only have English letters, digits and symbols."),
        PasswordProblem::TooLong => tr("ZIP의 암호는 99자까지입니다.", "The password of a ZIP archive can have no more than 99 characters."),
    });
    problem.map_or(Ok(()), |problem| Err(Failure::new(failure::INVALID_PASSWORD, problem).hint(tr("7z에는 어떤 암호든 쓸 수 있습니다.", "The 7z format takes any password."))))
}

fn existing(path: &Path) -> Result<PathBuf, Failure> {
    let path = opening::absolute(path)?;
    path.symlink_metadata().map_err(|e| Failure::io(tr("넣을 파일을 찾지", "find what to put into the archive"), &path, &e))?;
    Ok(path)
}

// ---- what is there already ----

/// What is called like the new archive already, or like one of its volumes.
#[derive(Default)]
struct There {
    /// The old archive that has to go, with all volumes that it certainly consists of.
    old: Known,
    /// The same for one that is called like the volumes of the new archive: "a.zip.001" and so on.
    old_volumes: Known,
    /// Why nobody can tell what belongs to the old archive.
    doubt: Option<Failure>,
}

/// "a.zip.001" for the first volume of "a.zip".
fn volume_path(target: &Path, number: usize) -> PathBuf {
    let mut name = target.as_os_str().to_os_string();
    name.push(format!(".{number:03}"));
    PathBuf::from(name)
}

fn is_same_path(one: &Path, other: &Path) -> bool {
    one.to_string_lossy().to_lowercase() == other.to_string_lossy().to_lowercase()
}

/// Names alone say nothing about what belongs to an archive, so it is opened to see that, but only if there are such names and if something is
/// going to be replaced.
fn look(target: &Path, is_split: bool, may_replace: bool, password: Option<&str>, control: &Arc<Control>) -> Result<There, Failure> {
    let known = |path: &Path| (path.to_path_buf(), Identity::of(path).ok());
    let mut there = There::default();
    if exists(target) {
        there.old = vec![known(target)];
        let set = VolumeSet::find(target);
        // "a.z01" and so on may be the first volumes of an old "a.zip".
        if may_replace && set.kind == VolumeKind::ZipSplit && is_same_path(&set.first, target) {
            match volumes_of(target, password, control)? {
                Volumes::Certain(volumes) => there.old = volumes,
                // The end of a split archive without its list looks like that as well.
                Volumes::None(doubt) | Volumes::Unsure(doubt) => there.doubt = Some(doubt),
            }
        }
    }
    let first = volume_path(target, 1);
    if is_split && exists(&first) {
        if !may_replace {
            there.old_volumes = vec![known(&first)];
            return Ok(there);
        }
        match volumes_of(&first, password, control)? {
            Volumes::Certain(volumes) => there.old_volumes = volumes,
            // It stays, whatever happens. The new archive may be a single file, and then that is in nobody's way.
            Volumes::None(_) => {}
            Volumes::Unsure(doubt) => there.doubt = there.doubt.or(Some(doubt)),
        }
    }
    Ok(there)
}

enum Volumes {
    /// All of them, and nothing else.
    Certain(Known),
    /// It is no archive.
    None(Failure),
    /// It is one, but something about it is wrong, or it is not clear where it ends.
    Unsure(Failure),
}

/// What the archive that begins with this file consists of. Only its list is read.
fn volumes_of(first: &Path, password: Option<&str>, control: &Arc<Control>) -> Result<Volumes, Failure> {
    let unsure = |why: String| {
        let message = trf!("어느 파일까지가 원래 압축파일인지 확실하지 않아서 아무것도 바꾸지 않습니다: {why}\n{}", "Nothing is replaced, because it is not certain which files belong to the old archive: {why}\n{}", first.display());
        Failure::new(failure::NOT_CHANGEABLE, message).hint(tr("다른 이름을 쓰거나 원래 파일을 직접 치우세요.", "Use another name, or remove the old files yourself.")).with("path", first)
    };
    let options = OpenOptions { password: password.map(str::to_string), control: control.clone(), no_unpack: true, ..Default::default() };
    Ok(match Archive::open(first, &options) {
        Ok(archive) => {
            let info = &archive.info;
            match info.defects().into_iter().next() {
                _ if info.volumes_unsure => Volumes::Unsure(unsure(tr("이름만 분할 파일 같은 것이 있음", "some files may only be called like volumes").into())),
                Some(defect) if info.damaged || info.missing_volume.is_some() => Volumes::Unsure(unsure(defect.reason)),
                _ => Volumes::Certain(info.known_volumes()),
            }
        }
        Err(Error::Cancelled) => return Err(Error::Cancelled.into()),
        Err(e @ Error::NotArchive) => Volumes::None(unsure(e.to_string())),
        Err(e) => Volumes::Unsure(unsure(e.to_string())),
    })
}

/// Decides what has to go for so many new files. It is an error if something else is in their way, or if that would be two archives.
fn make_way(target: &Path, count: usize, old: Known, old_volumes: Known) -> Result<Known, Failure> {
    let refused = |message: String, path: &Path| {
        let hint = tr("다른 이름을 쓰거나 그 파일을 옮기세요.", "Use another name, or move that file.");
        Err(Failure::new(failure::DESTINATION_EXISTS, message).hint(hint).with("path", path))
    };
    let old = match (old.first(), old_volumes.first()) {
        // If the new one is a single file again, as the old one was, an archive in volumes next to them is in nobody's way.
        (Some(_), _) if count == 1 => old,
        // Each of them is complete without the other, and nobody has said that both of them may go.
        (Some((one, _)), Some((other, _))) => {
            let message = trf!("서로 다른 압축파일 두 개가 이 이름을 쓰고 있어서 아무것도 바꾸지 않았습니다.\n{}\n{}", "Nothing was replaced, because two different archives have this name.\n{}\n{}", one.display(), other.display());
            return refused(message, other);
        }
        _ => [old, old_volumes].concat(),
    };
    match find_stranger(target, count, &old) {
        Some(stranger) => refused(trf!("원래 압축파일의 것이 아닌 파일이 새 압축파일의 자리에 있어서 아무것도 바꾸지 않았습니다.\n{}", "Nothing was changed, because a file that is no part of an old archive is in the way of the new one.\n{}", stranger.display()), &stranger),
        None => Ok(old),
    }
}

/// Something that is not from the old archive, but is where one of the new files goes, or looks like one more volume behind them.
fn find_stranger(target: &Path, count: usize, old: &Known) -> Option<PathBuf> {
    if count == 1 {
        return (exists(target) && !old.iter().any(|(path, _)| is_same_path(path, target))).then(|| target.to_path_buf());
    }
    // There can be thousands of them.
    let name = |path: &Path| path.to_string_lossy().to_lowercase();
    let known: HashSet<String> = old.iter().map(|(path, _)| name(path)).collect();
    (1..=count + 1).map(|number| volume_path(target, number)).find(|place| !known.contains(&name(place)) && exists(place))
}

/// Why nothing can be written there, if that is so.
fn check_taken(args: &Args, target: &Path, old: &Known, inputs: &[PathBuf]) -> Option<Failure> {
    let (first, _) = old.first()?;
    let taken = |message: String| Failure::new(failure::DESTINATION_EXISTS, message).with("path", first);
    if old.iter().any(|(path, _)| path.is_dir()) {
        return Some(taken(trf!("같은 이름의 폴더가 있습니다.\n{}", "A folder has this name already.\n{}", first.display())));
    }
    if !args.has("--overwrite") {
        return Some(taken(trf!("이미 있습니다.\n{}", "It exists already.\n{}", first.display())).hint(tr("다른 이름을 쓰거나 --overwrite를 주세요.", "Use another name, or pass --overwrite.")));
    }
    // It would be packed into the one that replaces it.
    let inputs: Vec<PathBuf> = inputs.iter().filter_map(|input| input.canonicalize().ok()).collect();
    let is_input = |path: &Path| path.canonicalize().is_ok_and(|path| inputs.iter().any(|input| path.starts_with(input)));
    old.iter().any(|(path, _)| is_input(path)).then(|| {
        let message = trf!("덮어쓸 압축파일이 넣을 것 안에 있습니다.\n{}", "The archive to be overwritten is among the files to be packed.\n{}", target.display());
        Failure::new(failure::OUTPUT_INSIDE_INPUT, message).hint(tr("넣을 폴더 밖에 만드세요.", "Create it outside of the folders that are packed.")).with("path", first)
    })
}

/// Tries again for a moment while somebody else is using the file. Virus scanners like to look at fresh ones. Right before each time, it is asked
/// whether the files still are those that are meant. If not, nothing happens, and it is false.
fn patiently(is_same: impl Fn() -> bool, mut work: impl FnMut() -> io::Result<()>) -> io::Result<bool> {
    const MOST_RETRIES: u32 = 6;
    let mut attempt = 0;
    loop {
        if !is_same() {
            return Ok(false);
        }
        match work() {
            Err(e) if attempt < MOST_RETRIES && matches!(e.raw_os_error(), Some(5 | 32)) => std::thread::sleep(Duration::from_millis(20 << attempt)),
            result => return result.map(|()| true),
        }
        attempt += 1;
    }
}

/// Whether this is still the file that it was. Another name makes no difference.
fn is_still(path: &Path, known: &Option<Identity>) -> bool {
    known.is_some() && Identity::of(path).ok() == *known
}

/// A file that is to get another name.
struct Step<'a> {
    from: &'a Path,
    to: &'a Path,
    known: &'a Option<Identity>,
}

/// Gives the new archive the name of the old one. After an error, the old one is as it was, apart from what comes along with the error. Returns what
/// could not be deleted.
fn replace(created: &mut Created, own: &Known, old: &Known, target: &Path, control: &Control) -> Result<Vec<Problem>, (Error, Vec<Problem>)> {
    // From here on, it is too late for cancelling.
    let _sealed = control.seal().ok_or((Error::Cancelled, Vec::new()))?;
    if !own.iter().chain(old).all(|(path, known)| is_still(path, known)) {
        return Err((Error::Changed, Vec::new()));
    }
    let why = |path: &Path, result: io::Result<bool>| match result {
        Ok(true) => None,
        Ok(false) => Some(Error::Changed),
        Err(e) => Some(Error::io(tr("압축파일을 바꾸지", "replace the archive"), path, &e)),
    };
    let volumes: Vec<PathBuf> = if own.len() > 1 { (1..=own.len()).map(|number| volume_path(target, number)).collect() } else { vec![target.to_path_buf()] };
    let mut stays = Vec::new();
    match (&own[..], &old[..]) {
        // There is one of them at this path all the time.
        ([(new, known)], [(old, old_known)]) if is_same_path(old, &volumes[0]) => {
            let result = patiently(|| is_still(new, known) && is_still(old, old_known), || fs::rename(new, old));
            if let Some(error) = why(old, result) {
                return Err((error, Vec::new()));
            }
        }
        _ => {
            // The old ones only step aside at first, so that they can come back.
            let aside: Known = old.iter().map(|(path, known)| (path.with_file_name(format!("~dz-{}.old", unique_id())), *known)).collect();
            let away = old.iter().zip(&aside).map(|((from, known), (to, _))| Step { from, to, known });
            let steps: Vec<Step> = away.chain(own.iter().zip(&volumes).map(|((from, known), to)| Step { from, to, known })).collect();
            for (at, Step { from, to, known }) in steps.iter().enumerate() {
                let result = patiently(|| is_still(from, known), || rename_new(from, to));
                if let Some(error) = why(from, result) {
                    return Err((error, go_back(&steps[..at])));
                }
            }
            stays = discard(&aside);
        }
    }
    created.output = volumes[0].clone();
    created.volumes = volumes;
    Ok(stays)
}

/// Gives files their old names again. Returns those that it did not work for, where they are now, and how they were called.
fn go_back(steps: &[Step]) -> Vec<Problem> {
    let back = |step: &Step| {
        let reason = match patiently(|| is_still(step.to, step.known), || rename_new(step.to, step.from)) {
            Ok(true) => return None,
            Ok(false) => Error::Changed.to_string(),
            Err(e) => dz_engine::error::os_message(&e),
        };
        let name = step.from.file_name().unwrap_or_default().to_string_lossy();
        Some(Problem { path: step.to.to_string_lossy().into_owned(), reason: trf!("원래 이름({name})으로 되돌리지 못함: {reason}", "Could not get its name back ({name}): {reason}") })
    };
    steps.iter().rev().filter_map(back).collect()
}

/// For an error after which nothing of the new archive is wanted. Whatever stays all the same is told along with what has stayed before.
fn abandon(failure: Failure, own: &Known, mut left: Vec<Problem>) -> Failure {
    left.extend(discard(own));
    with_problems(failure, &left)
}

/// Deletes what was written here, as long as it still is that. Returns what stays.
fn discard(own: &Known) -> Vec<Problem> {
    let remove = |(path, known): &(PathBuf, Option<Identity>)| {
        let result = known.as_ref().map_or(Ok(false), |known| remove_same(path, known));
        let reason = match result {
            Ok(true) => return None,
            Ok(false) => tr("그동안 바뀌어서 남겼음", "Kept because it has changed in the meantime").to_string(),
            Err(e) => dz_engine::error::os_message(&e),
        };
        Some(Problem { path: path.to_string_lossy().into_owned(), reason })
    };
    own.iter().filter_map(remove).collect()
}

// ---- telling about it ----

/// What would go in, as far as that can be seen without reading any of it.
#[derive(Default)]
struct Tally {
    files: u64,
    dirs: u64,
    bytes: u64,
    /// What stays out.
    failures: Vec<Problem>,
}

fn count(inputs: &[PathBuf]) -> Tally {
    let mut tally = Tally::default();
    let mut waiting = inputs.to_vec();
    while let Some(path) = waiting.pop() {
        let problem = |reason: String| Problem { path: path.to_string_lossy().into_owned(), reason };
        match path.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() => tally.failures.push(problem(tr("바로가기 링크는 넣지 않음", "Links are not added").into())),
            Ok(meta) if meta.is_dir() => {
                tally.dirs += 1;
                match fs::read_dir(&path) {
                    // The rest of a folder that breaks off is missing in the archive as well.
                    Ok(entries) => entries.for_each(|entry| match entry {
                        Ok(entry) => waiting.push(entry.path()),
                        Err(e) => tally.failures.push(problem(dz_engine::error::os_message(&e))),
                    }),
                    Err(e) => tally.failures.push(problem(dz_engine::error::os_message(&e))),
                }
            }
            Ok(meta) => {
                tally.files += 1;
                tally.bytes = tally.bytes.saturating_add(meta.len());
            }
            Err(e) => tally.failures.push(problem(dz_engine::error::os_message(&e))),
        }
    }
    tally
}

fn rehearse(inputs: &[PathBuf], target: &Path, is_there: bool, mut fields: Fields, taken: Option<Failure>, output: &Output) -> Reply {
    let tally = count(inputs);
    output.done(&trf!("만들 압축파일: {} ({}, {})", "Would create {} ({}, {})", printable(&target.to_string_lossy()), files(tally.files), format_size(tally.bytes)));
    note_problems(output, tally.failures.iter());
    fields.extend(fields! { "output" => target, "exists" => is_there, "files" => tally.files, "dirs" => tally.dirs, "input_bytes" => tally.bytes });
    add_capped(&mut fields, ["failures", "failures_total", "failures_truncated"], tally.failures.iter().map(problem_json));
    let partial = || (!tally.failures.is_empty()).then(|| partial_failure(&tally.failures));
    Reply { fields, failure: taken.or_else(partial) }
}

fn partial_failure(problems: &[Problem]) -> Failure {
    let first = problems.first().map_or(String::new(), |problem| format!("{}: {}", problem.path, problem.reason));
    Failure::new(failure::PARTIAL, trf!("전부 이상 없이 담지는 못했습니다. {first}", "Not everything went in as it should. {first}"))
}

/// `refusal` tells why an old archive was not replaced.
#[allow(clippy::too_many_arguments)]
fn report(output: &Output, mut fields: Fields, created: &Created, problems: Vec<Problem>, left: Vec<Problem>, refusal: Option<String>, target: &Path, was_there: bool, is_verified: bool) -> Reply {
    let wrong: Vec<Problem> = created.failures.iter().cloned().chain(created.changed.iter().map(|changed| changed.problem.clone())).chain(problems.iter().cloned()).collect();
    let is_kept = refusal.is_some();
    let volumes: &[PathBuf] = if is_kept { &[] } else { &created.volumes };
    let packed = volumes.iter().filter_map(|volume| volume.metadata().ok()).map(|meta| meta.len()).sum::<u64>();
    fields.extend(fields! {
        "output" => if is_kept { target } else { created.output.as_path() },
        "files" => created.files,
        "packed_bytes" => packed,
        "verified" => is_verified.then_some(problems.is_empty()),
        "replaced" => was_there && !is_kept,
    });
    add_capped(&mut fields, ["volumes", "volumes_total", "volumes_truncated"], volumes.iter().map(Json::from));
    add_capped(&mut fields, ["failures", "failures_total", "failures_truncated"], wrong.iter().map(problem_json));
    add_problems(&mut fields, "left_behind", &left);
    note_problems(output, wrong.iter());
    note_problems(output, left.iter());
    if let Some(why) = refusal {
        let message = trf!("새 압축파일을 만들었지만 원래 있던 것을 바꾸지 않았습니다. {why}", "A new archive was made, but the old one was not replaced. {why}");
        return Reply { fields, failure: Some(Failure::new(failure::PARTIAL, message).with("path", target)) };
    }
    output.done(&trf!("만들었습니다: {} ({}, {})", "Created {} ({}, {})", printable(&created.output.to_string_lossy()), files(created.files), format_size(packed)));
    Reply { fields, failure: (!wrong.is_empty()).then(|| partial_failure(&wrong)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Also after cancelling: what could not be cleaned up is told, whoever has left it.
    #[test]
    fn nobody_is_left_alone_with_what_stays() {
        let dir = std::env::temp_dir().join(format!("dz-cli-abandon-{}", unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str| {
            let path = dir.join(name);
            fs::write(&path, name).unwrap();
            let known = Identity::of(&path).ok();
            (path, known)
        };
        let own = vec![write("1.tmp"), write("2.tmp")];
        // Somebody has written to this one, so it is not what was made here.
        fs::write(&own[1].0, "somebody else has changed it").unwrap();
        let before = vec![Problem { path: "a.zip".into(), reason: "held".into() }];
        let failure = abandon(Error::Cancelled.into(), &own, before);
        let Some((_, Json::List(left))) = failure.details.iter().find(|(name, _)| *name == "left_behind") else { panic!("{failure:?}") };
        let left: Vec<String> = left.iter().map(Json::to_string).collect();
        assert!(failure.code == failure::CANCELLED && left.len() == 2 && left[0].contains("held") && left[1].contains("2.tmp"), "{left:?}");
        assert!(!own[0].0.exists() && own[1].0.exists());
        // Without anything to tell, it is an error like any other.
        fs::remove_file(&own[1].0).unwrap();
        assert!(abandon(Error::Cancelled.into(), &own, Vec::new()).details.is_empty());
        fs::remove_dir(dir).unwrap();
    }

    /// As many as there can be, and with other capital letters.
    #[test]
    fn strangers_are_found_among_many() {
        let dir = std::env::temp_dir().join(format!("dz-cli-many-{}", unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("a.zip");
        let old: Known = (1..=5000).map(|number| (dir.join(format!("A.ZIP.{number:03}")), None)).collect();
        for number in [1, 2, 5001] {
            fs::write(volume_path(&target, number), "x").unwrap();
        }
        let find = |count: usize, old: &Known| find_stranger(&target, count, old).map(|path| path.file_name().unwrap().to_string_lossy().into_owned());
        assert_eq!((find(4999, &old), find(5000, &old), find(5001, &old)), (None, Some("a.zip.5001".into()), Some("a.zip.5001".into())));
        assert_eq!((find(2, &old[..1].to_vec()), find(2, &Vec::new()), find(1, &old)), (Some("a.zip.002".into()), Some("a.zip.001".into()), None));
        fs::write(&target, "x").unwrap();
        assert_eq!((find(1, &old), find(1, &vec![(dir.join("A.zip"), None)])), (Some("a.zip".into()), None));
        fs::remove_dir_all(dir).unwrap();
    }
}

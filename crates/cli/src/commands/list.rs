//! `dz list`: what is in an archive, as much of it as somebody wants to see.

use std::collections::HashSet;

use dz_engine::lang::tr;
use dz_engine::names::sort_key;
use dz_engine::util::format_count;
use dz_engine::{trf, Item};

use super::{add_problems, limit, note_problems};
use crate::args::Args;
use crate::failure::Failure;
use crate::json::{printable, Json};
use crate::output::{Mode, Output, Reply};
use crate::paths::{self, Pattern};
use crate::{console, fields, opening};

pub fn run(args: &Args, output: &Output) -> Result<Reply, Failure> {
    args.forbid_both("--files-only", "--dirs-only")?;
    let patterns: Vec<Pattern> = args.all("--glob").map(|text| Pattern::new(&text, false)).collect();
    let password = opening::password(args)?;
    let archive = opening::open(args, password, &console::control())?;
    let info = &archive.info;
    // Everything below it, but not the folder itself.
    let below: Option<HashSet<u32>> = match args.text("--dir").map(|dir| format!("{}/", dir.trim_end_matches(['/', '\\']))) {
        Some(dir) if paths::parts(&dir.replace('\\', "/")).next().is_some() => {
            let found = paths::find(info, &dir)?;
            let is_itself = |item: &Item| item.is_dir && found.folders.iter().any(|folder| paths::parts(folder).eq(paths::parts(&item.path)));
            Some(found.inside.iter().filter(|item| !is_itself(item)).map(|item| item.index).collect())
        }
        // The folder that everything is in.
        _ => None,
    };
    let (files_only, dirs_only) = (args.has("--files-only"), args.has("--dirs-only"));
    let is_wanted = |item: &&Item| {
        !(files_only && item.is_dir || dirs_only && !item.is_dir)
            && below.as_ref().is_none_or(|below| below.contains(&item.index))
            && (patterns.is_empty() || patterns.iter().any(|pattern| pattern.fits(&item.path)))
    };
    let mut items: Vec<&Item> = info.items.iter().filter(is_wanted).collect();
    match args.text("--sort").as_deref() {
        Some("name") => items.sort_by_cached_key(|item| sort_key(&item.path)),
        // With the largest last, so that --reverse has it first. What nobody knows comes before all of them.
        Some("size") => items.sort_by_key(|item| item.size.filter(|_| !item.is_dir)),
        Some("packed") => items.sort_by_key(|item| item.packed.filter(|_| !item.is_dir)),
        Some("modified") => items.sort_by_key(|item| item.modified),
        _ => {}
    }
    if args.has("--reverse") {
        items.reverse();
    }

    let matched = items.len();
    let offset = usize::try_from(args.number("--offset").unwrap_or(0)).unwrap_or(usize::MAX);
    let shown = &items[offset.min(matched)..];
    let shown = &shown[..limit(args, "--limit").min(shown.len())];
    let end = offset.min(matched) + shown.len();
    let is_cut = end < matched;
    for item in shown {
        let went_out = match output.mode {
            Mode::Text => output.line(&row(item)),
            Mode::Json => true,
            Mode::Ndjson => output.event("entry", paths::entry_json(item)),
        };
        if !went_out {
            break;
        }
    }
    let defects = info.defects();
    if is_cut {
        let (end, all) = (format_count(end as u64), format_count(matched as u64));
        output.note(&trf!("{all}개 가운데 {end}번째까지입니다. 이어서 보려면 --offset, 더 많이 보려면 --limit을 쓰세요.", "This is as far as entry {end} of {all}. Use --offset to go on, and --limit to see more."));
    } else if matched == 0 {
        output.note(tr("맞는 항목이 없습니다.", "There are no such entries."));
    }
    note_problems(output, defects.iter());

    let mut fields = fields! {
        "archive" => &info.path,
        "format" => info.format.as_str(),
        "total" => info.items.len(),
        "matched" => matched,
        "returned" => shown.len(),
        "offset" => offset,
        "truncated" => is_cut,
        "next_offset" => is_cut.then_some(end),
    };
    add_problems(&mut fields, "defects", &defects);
    if output.mode == Mode::Json {
        fields.push(("entries", shown.iter().map(|item| Json::from(paths::entry_json(item))).collect::<Vec<_>>().into()));
    }
    Ok(fields.into())
}

/// "2024-05-01T09:30:00Z    1234  docs/a.txt". Nothing is between the digits, because other programs cut them out of the line.
fn row(item: &Item) -> String {
    let modified = item.modified.map_or("-".to_string(), paths::iso_time);
    let size = item.size.filter(|_| !item.is_dir).map_or("-".to_string(), |size| size.to_string());
    let path = printable(&item.path);
    let end = if item.is_dir && !path.ends_with('/') { "/" } else { "" };
    let lock = if item.encrypted { " *" } else { "" };
    format!("{modified:<20} {size:>14}  {path}{end}{lock}")
}


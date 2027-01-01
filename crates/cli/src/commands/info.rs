//! `dz info`: what an archive is like as a whole.

use dz_engine::lang::tr;
use dz_engine::trf;
use dz_engine::util::{format_count, format_size};

use super::{add_problems, files, note_problems};
use crate::args::Args;
use crate::failure::{add_capped, Failure};
use crate::json::{printable, Json};
use crate::output::{Output, Reply};
use crate::{console, fields, opening};

/// In characters. Some archives bring a whole manual.
const MOST_COMMENT: usize = 4000;

pub fn run(args: &Args, output: &Output) -> Result<Reply, Failure> {
    let password = opening::password(args)?;
    let archive = opening::open(args, password, &console::control())?;
    let info = &archive.info;
    let (mut all_files, mut dirs, mut unknown, mut encrypted) = (0usize, 0usize, 0usize, 0usize);
    for item in &info.items {
        if item.is_dir {
            dirs += 1;
        } else {
            all_files += 1;
            unknown += item.size.is_none() as usize;
            encrypted += item.encrypted as usize;
        }
    }
    let unpacked = info.unpacked_size();
    // Without all sizes, this would be wrong.
    let ratio = (unpacked > 0 && unknown == 0).then(|| info.packed_size as f64 / unpacked as f64);
    let comment: String = info.comment.chars().take(MOST_COMMENT).collect();
    let defects = info.defects();

    let yes_no = |is_so: bool| if is_so { tr("예", "yes") } else { tr("아니요", "no") };
    let line = |name: &str, value: &str| output.line(&format!("{name}: {}", printable(value)));
    line(tr("압축파일", "Archive"), &info.path.to_string_lossy());
    line(tr("형식", "Format"), &info.format);
    line(tr("내용", "Contents"), &trf!("{}, 폴더 {}개", files(all_files as u64), format_count(dirs as u64); "{}, {}", files(all_files as u64), dz_engine::lang::many(dirs as u64, "folder")));
    let share = ratio.map_or(String::new(), |ratio| format!(" ({:.1}%)", ratio * 100.0));
    line(tr("크기", "Size"), &format!("{} -> {}{share}", format_size(unpacked), format_size(info.packed_size)));
    line(tr("암호화", "Encrypted"), if info.headers_encrypted { tr("예(이름까지)", "yes, also the names") } else { yes_no(info.encrypted) });
    line(tr("통합 압축(솔리드)", "Solid"), yes_no(info.solid));
    if info.is_split() {
        line(tr("분할", "Volumes"), &format_count(info.volumes.len() as u64));
    }
    if let Some(page) = info.code_page {
        line(tr("이름의 코드 페이지", "Code page of names"), &page.to_string());
    }
    if !comment.is_empty() {
        line(tr("설명", "Comment"), &comment);
    }
    note_problems(output, defects.iter());

    let mut fields = fields! {
        "archive" => &info.path,
        "format" => info.format.as_str(),
        "handler" => info.handler_name(),
        "files" => all_files,
        "dirs" => dirs,
        "unpacked_bytes" => unpacked,
        "files_of_unknown_size" => unknown,
        "packed_bytes" => info.packed_size,
        "compression_ratio" => ratio,
        "encrypted" => info.encrypted,
        "names_encrypted" => info.headers_encrypted,
        "encrypted_files" => encrypted,
        "split" => info.is_split(),
    };
    let volume = |path: &std::path::PathBuf| -> Json { fields! { "path" => path, "bytes" => path.metadata().ok().map(|meta| meta.len()) }.into() };
    add_capped(&mut fields, ["volumes", "volumes_total", "volumes_truncated"], info.volumes.iter().map(volume));
    fields.extend(fields! {
        "missing_volume" => info.missing_volume.as_deref(),
        "random_access" => info.random_access(),
        "solid" => info.solid,
        "codepage" => info.code_page,
        "comment_truncated" => comment.len() < info.comment.len(),
        "comment" => comment,
    });
    add_problems(&mut fields, "defects", &defects);
    Ok(fields.into())
}

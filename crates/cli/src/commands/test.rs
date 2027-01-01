//! `dz test`: whether everything in an archive can be decompressed.

use dz_engine::create::test_and_count;
use dz_engine::lang::many;
use dz_engine::trf;
use dz_engine::util::{format_count, format_size};

use super::{files, note_problems, progress_of, with_left};
use crate::args::Args;
use crate::failure::{self, add_capped, problem_json, Failure};
use crate::output::{Output, Reply};
use crate::{console, fields, opening};

pub fn run(args: &Args, output: &Output) -> Result<Reply, Failure> {
    let password = opening::password(args)?;
    let control = console::control();
    let mut archive = opening::open(args, password, &control)?;
    opening::unlock(&mut archive, &control, |_| true)?;
    let progress = progress_of(&control);
    let tested = output.watch("test", &progress, || test_and_count(&archive, &progress)).map_err(|e| with_left(e.into(), &progress))?;
    let info = &archive.info;
    let count = info.items.iter().filter(|item| !item.is_dir).count();

    let mut fields = fields! {
        "archive" => &info.path,
        "format" => info.format.as_str(),
        "files" => count,
        "intact_files" => tested.files,
        "bytes" => tested.bytes,
    };
    add_capped(&mut fields, ["defects", "defects_total", "defects_truncated"], tested.problems.iter().map(problem_json));
    if tested.problems.is_empty() {
        output.done(&trf!("이상 없음: {}, {}", "No problems: {}, {}", files(tested.files), format_size(tested.bytes)));
        return Ok(fields.into());
    }
    note_problems(output, tested.problems.iter());
    let found = tested.problems.len() as u64;
    let message = trf!("문제 {}건을 찾았습니다. 이상 없는 파일은 {}개입니다.", format_count(found), format_count(tested.files); "Found {}. {} intact.", many(found, "problem"), many(tested.files, "file") + if tested.files == 1 { " is" } else { " are" });
    Ok(Reply { fields, failure: Some(Failure::new(failure::DEFECTS_FOUND, message)) })
}

//! What the commands do. Each of them reads its arguments, lets the engine work, and says what came out of it.

mod create;
mod extract;
mod info;
mod list;
mod read;
mod rename;
mod search;
mod test;

use std::sync::Arc;

use dz_engine::extract::{Problem, Progress};
use dz_engine::lang::many;
use dz_engine::streams::lock;
use dz_engine::util::format_count;
use dz_engine::{trf, Control};

use crate::args::Args;
use crate::failure::{problem_json, Failure};
use crate::fields;
use crate::json::{printable, Fields, Json};
use crate::output::{Output, Reply};
use crate::schema;
use crate::spec::Command;

pub fn run(name: &str, args: &Args, output: &Output) -> Result<Reply, Failure> {
    match name {
        "info" => info::run(args, output),
        "list" => list::run(args, output),
        "read" => read::run(args, output),
        "search" => search::run(args, output),
        "extract" => extract::run(args, output),
        "create" => create::run(args, output),
        "test" => test::run(args, output),
        "rename" => rename::run(args, output),
        // That is the only one left.
        _ => {
            let about = args.places_from(0).next().map(|name| name.to_string_lossy().into_owned());
            let command = about.map(|name| Command::named(&name).ok_or_else(|| crate::args::no_command(&name))).transpose()?;
            describe(command, output)
        }
    }
}

/// The same for `dz schema` and for `--help --json`. It is JSON in any case, because nobody else has a use for it.
pub fn describe(command: Option<&'static Command>, output: &Output) -> Result<Reply, Failure> {
    let about = schema::describe(command);
    if output.is_text() {
        let mut fields = fields! { "ok" => true, "command" => "schema" };
        fields.extend(about);
        output.line(&Json::Map(fields).pretty());
        return Ok(Reply::default());
    }
    Ok(about.into())
}

/// How many of something are wanted. Zero stands for all of them.
fn limit(args: &Args, name: &str) -> usize {
    match args.number(name).unwrap_or(0) {
        0 => usize::MAX,
        limit => usize::try_from(limit).unwrap_or(usize::MAX),
    }
}

fn progress_of(control: &Arc<Control>) -> Arc<Progress> {
    Arc::new(Progress { control: control.clone(), ..Default::default() })
}

/// What could not be cleaned up. It is there after an error as well, because somebody has to do it then.
fn left_behind(progress: &Progress) -> Vec<Problem> {
    std::mem::take(&mut *lock(&progress.left))
}

/// For an error that has left something behind.
fn with_left(failure: Failure, progress: &Progress) -> Failure {
    with_problems(failure, &left_behind(progress))
}

/// The same for whoever knows already what that is.
fn with_problems(failure: Failure, left: &[Problem]) -> Failure {
    if left.is_empty() { failure } else { failure.with("left_behind", left.iter().take(100).map(problem_json).collect::<Vec<_>>()) }
}

/// A few of them for people to look at. Programs have a list of their own.
fn note_problems<'a>(output: &Output, problems: impl ExactSizeIterator<Item = &'a Problem>) {
    const MOST: usize = 20;
    let more = problems.len().saturating_sub(MOST) as u64;
    problems.take(MOST).for_each(|problem| output.note(&format!("{}: {}", printable(&problem.path), printable(&problem.reason))));
    if more > 0 {
        output.note(&trf!("그 밖에 {}개 더", format_count(more); "and {} more", format_count(more)));
    }
}

/// "3개", "3 files"
fn files(count: u64) -> String {
    trf!("파일 {}개", format_count(count); "{}", many(count, "file"))
}

fn add_problems(fields: &mut Fields, name: &'static str, problems: &[Problem]) {
    fields.push((name, problems.iter().take(100).map(problem_json).collect::<Vec<_>>().into()));
}


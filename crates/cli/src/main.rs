//! `dz`, the engine of DobongZip for the command line. It is made for programs that call other programs, such as AI agents: it never asks
//! anything, whatever it writes can be read by a machine, every way to end has a number of its own, and nothing is lost by accident.
//!
//! - `spec.rs` has every command and flag in one table. `args.rs` reads the command line by it, `schema.rs` makes the help and `dz schema` of it.
//! - `output.rs` is the only place that writes results, and `failure.rs` knows what can go wrong and which number that has.
//! - `opening.rs` opens archives and deals with passwords, `paths.rs` finds something in them.
//! - `commands/` does the work, with one file for every command.

mod args;
mod codec;
mod commands;
mod console;
mod failure;
mod json;
mod opening;
mod output;
mod paths;
mod schema;
mod spec;

use std::ffi::OsString;
use std::panic::{catch_unwind, AssertUnwindSafe};

use dz_engine::lang::{set_english, tr, windows_is_korean};
use dz_engine::trf;

use args::Args;
use failure::Failure;
use output::{Mode, Output, Reply};

fn main() {
    let words: Vec<OsString> = std::env::args_os().skip(1).collect();
    std::process::exit(run(&words));
}

fn run(words: &[OsString]) -> i32 {
    let speak = |lang: Option<String>| set_english(lang.map_or_else(|| !windows_is_korean(), |lang| lang != "ko"));
    // If something is wrong with the arguments, this is all there is to go by.
    let (asked_mode, asked_lang, asked_command) = args::guess(words);
    speak(asked_lang);
    let parsed = args::parse(words);
    let (mode, command) = match &parsed {
        Ok(args) => {
            speak(args.text("--lang"));
            (args.mode(), args.command)
        }
        Err(_) => (asked_mode, asked_command),
    };
    let (usual_mode, wrong_mode) = usual_mode();
    let is_quiet = parsed.as_ref().is_ok_and(|args| args.has("--quiet"));
    let output = Output::new(mode.or(usual_mode).unwrap_or(Mode::Text), is_quiet, command.map(|command| command.name));
    if words.is_empty() {
        // Whoever has no idea should get one.
        eprintln!("{}", schema::help(None));
        return if output.is_text() { failure::USAGE.exit } else { output.finish(parsed.map(|_| Reply::default())) };
    }
    let result = match (parsed, wrong_mode) {
        (Err(failure), _) => Err(failure),
        // Nobody could make anything of the answer, or it would be the wrong one.
        (Ok(_), Some(failure)) if mode.is_none() => Err(failure),
        (Ok(args), _) => catch_unwind(AssertUnwindSafe(|| dispatch(&args, &output))).unwrap_or_else(|_| {
            Err(Failure::new(failure::INTERNAL, tr("dz의 버그로 멈췄습니다.", "dz has stopped because of a bug in it.")).hint(tr("표준 오류에 나온 내용을 함께 알려 주세요.", "Please report this together with what is on the standard error stream.")))
        }),
    };
    output.finish(result)
}

/// What DZ_OUTPUT says, or why that makes no sense.
fn usual_mode() -> (Option<Mode>, Option<Failure>) {
    let Some(name) = std::env::var_os("DZ_OUTPUT").filter(|name| !name.is_empty()) else { return (None, None) };
    let name = name.to_string_lossy();
    let mode = Mode::named(&name);
    let failure = || Failure::usage(trf!("DZ_OUTPUT의 값이 잘못되었습니다: {name}", "Wrong value for DZ_OUTPUT: {name}")).hint(trf!("다음 가운데 하나입니다: {}", "It is one of these: {}", Mode::NAMES.join(", ")));
    (mode, mode.is_none().then(failure))
}

fn dispatch(args: &Args, output: &Output) -> Result<Reply, Failure> {
    if args.has("--version") {
        output.line(&format!("dz {}", schema::VERSION));
        output.done(schema::PARTS);
        return Ok(fields! { "name" => "dz", "version" => schema::VERSION, "contains" => schema::PARTS }.into());
    }
    if args.has("--help") && output.is_text() {
        output.line(&schema::help(args.command));
        return Ok(Reply::default());
    }
    codec::load(args, output)?;
    match args.command {
        Some(command) if !args.has("--help") => commands::run(command.name, args, output),
        command => commands::describe(command, output),
    }
}

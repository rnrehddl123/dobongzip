//! What this program can do: as JSON for programs, and as text for people. Both come from the table in `spec.rs`.

use dz_engine::lang::tr;
use dz_engine::sevenzip::{Library, DLL_VERSION};
use dz_engine::trf;

use crate::codec;
use crate::failure::{self, Code, ALL, EXITS};
use crate::fields;
use crate::json::{Fields, Json};
use crate::spec::{Command, Flag, Kind, Place, COMMANDS, ENVIRONMENT, GLOBAL, MODES, NOTES};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Whose work is in this program as well, and under which license.
pub const PARTS: &str = "7-Zip (GNU LGPL 2.1, unRAR restriction), zlib-rs (Zlib License)";

/// Programs and the like, which the engine does not open either, see `IGNORED_FORMATS` in its `archive.rs`.
const NO_ARCHIVES: [&str; 11] = ["PE", "COFF", "TE", "ELF", "MachO", "Mub", "IHex", "Base64", "SWF", "SWFc", "FLV"];

/// Everything, or what there is to know about one of the commands.
pub fn describe(only: Option<&'static Command>) -> Fields {
    let strings = |list: &[&str]| -> Json { list.iter().map(|text| Json::from(*text)).collect::<Vec<_>>().into() };
    let mut fields = fields! { "name" => "dz", "version" => VERSION };
    let global: Vec<Json> = GLOBAL.iter().map(flag_json).collect();
    if only.is_none() {
        // Without the library, this still is of use.
        let formats = Library::get().map(|library| library.formats.as_slice()).unwrap_or_default();
        let readable = formats.iter().filter(|format| !NO_ARCHIVES.contains(&format.name.as_str()));
        let readable: Vec<Json> = readable.map(|format| fields! { "name" => format.name.as_str(), "extensions" => format.extensions.iter().map(|(extension, _)| Json::from(extension.as_str())).collect::<Vec<_>>() }.into()).collect();
        fields.extend(fields! {
            "seven_zip" => DLL_VERSION,
            "codec_loaded" => dz_engine::codec::is_loaded(),
            "codec_source" => codec::source(),
            "formats" => fields! { "read" => readable, "write" => strings(&["zip", "7z"]), "rename" => strings(&["zip", "7z"]) },
            "output_modes" => MODES.iter().map(|(name, about)| fields! { "name" => *name, "about" => about.get() }.into()).collect::<Vec<Json>>(),
            "encoding" => "utf-8",
            "environment" => ENVIRONMENT.iter().map(|(name, about)| fields! { "name" => *name, "about" => about.get() }.into()).collect::<Vec<Json>>(),
            "envelope" => fields! {
                "success" => r#"{"ok":true,"command":"<command>",...}"#,
                "error" => r#"{"ok":false,"command":"<command>",...,"error":{"code":"<CODE>","message":"...","retryable":false,"exit_code":1,"hint":"..."|null,...}}"#,
                "warnings" => "[string], only if there are any",
            },
            "notes" => NOTES.iter().map(|note| Json::from(note.get())).collect::<Vec<_>>(),
        });
    }
    fields.push(("exit_codes", exits_json(only)));
    fields.push(("error_codes", codes_of(only).into_iter().map(code_json).collect::<Vec<_>>().into()));
    fields.push(("global_flags", global.into()));
    fields.push(("commands", COMMANDS.iter().filter(|command| only.is_none_or(|only| only.name == command.name)).map(command_json).collect::<Vec<_>>().into()));
    fields
}

/// Codes that every command can end with.
const COMMON: [&Code; 7] = [failure::OPERATION_FAILED, failure::ACCESS_DENIED, failure::FILE_IN_USE, failure::CODEC_NOT_LOADED, failure::INTERNAL, failure::USAGE, failure::CANCELLED];

fn codes_of(only: Option<&Command>) -> Vec<&'static Code> {
    ALL.iter().copied().filter(|code| only.is_none_or(|command| command.codes.contains(code) || COMMON.contains(code))).collect()
}

fn exits_json(only: Option<&Command>) -> Json {
    let codes = codes_of(only);
    let exits = EXITS.iter().filter(|(exit, _)| *exit == 0 || codes.iter().any(|code| code.exit == *exit));
    exits.map(|(exit, about)| fields! { "code" => *exit as u32, "meaning" => about.get() }.into()).collect::<Vec<Json>>().into()
}

fn code_json(code: &Code) -> Json {
    fields! { "code" => code.name, "exit_code" => code.exit as u32, "retryable" => code.is_retryable, "meaning" => code.about.get() }.into()
}

fn flag_json(flag: &Flag) -> Json {
    let mut fields = fields! { "name" => flag.name };
    if let Some(short) = flag.short {
        fields.push(("short", short.into()));
    }
    fields.push(("type", flag.kind.name().into()));
    if let Kind::Choice(choices) = flag.kind {
        fields.push(("choices", choices.iter().map(|choice| Json::from(*choice)).collect::<Vec<_>>().into()));
    }
    let default = match flag.kind {
        Kind::Switch => Json::Bool(false),
        Kind::Number | Kind::Size => flag.default.and_then(|default| default.parse::<u64>().ok()).into(),
        _ => flag.default.into(),
    };
    fields.push(("default", default));
    if flag.repeats {
        fields.push(("repeatable", true.into()));
    }
    fields.push(("about", flag.about.get().into()));
    fields.into()
}

fn place_json(place: &Place) -> Json {
    fields! { "name" => place.name, "required" => place.is_required, "repeatable" => place.repeats, "about" => place.about.get() }.into()
}

fn command_json(command: &Command) -> Json {
    let typed = |list: &[(&'static str, &'static str)]| -> Json { Json::Map(list.iter().map(|(name, kind)| (*name, Json::from(*kind))).collect()) };
    fields! {
        "name" => command.name,
        "about" => command.about.get(),
        "usage" => usage(command),
        "writes_to_disk" => command.changes,
        "arguments" => command.places.iter().map(place_json).collect::<Vec<_>>(),
        "flags" => command.flags().map(flag_json).collect::<Vec<_>>(),
        "result" => typed(command.fields),
        "events" => typed(command.events),
        "error_codes" => codes_of(Some(command)).iter().map(|code| Json::from(code.name)).collect::<Vec<_>>(),
        "notes" => command.more.iter().map(|text| Json::from(text.get())).collect::<Vec<_>>(),
        "examples" => command.examples.iter().map(|example| Json::from(*example)).collect::<Vec<_>>(),
    }
    .into()
}

/// "dz list <archive> [flags]"
pub fn usage(command: &Command) -> String {
    let place = |place: &Place| {
        let name = format!("{}{}", place.name, if place.repeats { "..." } else { "" });
        if place.is_required { format!(" <{name}>") } else { format!(" [{name}]") }
    };
    let places: String = command.places.iter().map(place).collect();
    format!("dz {}{places} [{}]", command.name, tr("옵션", "flags"))
}

pub fn help(only: Option<&Command>) -> String {
    let mut out = String::new();
    let mut add = |text: &str| {
        out.push_str(text);
        out.push('\n');
    };
    let title = |text: &str| format!("\n{text}:");
    match only {
        Some(command) => {
            add(command.about.get());
            add(&title(tr("사용법", "Usage")));
            add(&format!("  {}", usage(command)));
            if !command.places.is_empty() {
                add(&title(tr("인자", "Arguments")));
                command.places.iter().for_each(|place| add(&format!("  {:<12} {}", place.name, place.about.get())));
            }
            if command.flags().next().is_some() {
                add(&title(tr("옵션", "Flags")));
                command.flags().for_each(|flag| add(&flag_help(flag)));
            }
            for text in command.more {
                add(&format!("\n{}", text.get()));
            }
            add(&title(tr("예", "Examples")));
            command.examples.iter().for_each(|example| add(&format!("  {example}")));
        }
        None => {
            add(&trf!("dz {VERSION} - 도봉집의 명령줄 프로그램", "dz {VERSION} - DobongZip for the command line"));
            add(&title(tr("사용법", "Usage")));
            add(&format!("  dz <{}> ... [{}]", tr("명령", "command"), tr("옵션", "flags")));
            add(&title(tr("명령", "Commands")));
            COMMANDS.iter().for_each(|command| add(&format!("  {:<8} {}", command.name, command.about.get())));
            add(&title(tr("종료 코드", "Exit codes")));
            EXITS.iter().for_each(|(exit, about)| add(&format!("  {exit:<4} {}", about.get())));
        }
    }
    add(&title(tr("모든 명령의 옵션", "Flags of every command")));
    GLOBAL.iter().for_each(|flag| add(&flag_help(flag)));
    if only.is_none() {
        add(tr("\ndz <명령> --help로 명령마다 자세히, dz schema로 모든 것을 JSON으로 볼 수 있습니다.", "\nRun dz <command> --help for more about a command, and dz schema for everything as JSON."));
    }
    out.truncate(out.trim_end().len());
    out
}

fn flag_help(flag: &Flag) -> String {
    let short = flag.short.map_or(String::new(), |short| format!("{short}, "));
    let value = match flag.kind {
        Kind::Choice(choices) => format!(" <{}>", choices.join("|")),
        Kind::Switch => String::new(),
        kind => format!(" {}", kind.placeholder()),
    };
    let default = flag.default.map_or(String::new(), |default| trf!(" (기본값 {default})", " (default {default})"));
    format!("  {short}{}{value}\n      {}{default}", flag.name, flag.about.get())
}

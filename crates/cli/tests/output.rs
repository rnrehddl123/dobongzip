//! What every command has in common: the three ways to answer, the exit codes, the help, and the codec.

mod common;

use std::io::Read;
use std::process::Stdio;

use common::*;

include!("../../engine/tests/common/codec.rs");

#[test]
fn every_mode_says_the_same_in_its_own_way() {
    let dir = TempDir::new("cli-modes");
    pack(&dir, "a.zip", &[]);
    let text = dz(&dir.0, &["list", "a.zip"]).expect(0);
    assert!(text.text().contains("src/docs/b.txt") && Value::parse(text.text()).is_err(), "{}", text.text());

    let all = json(&dir.0, &["list", "a.zip"]);
    assert_eq!((all.text("command"), all.number("matched"), all.list("entries").len()), ("list", 6, 6));
    let (events, summary) = dz(&dir.0, &["list", "a.zip", "--ndjson"]).expect(0).events();
    assert_eq!((events.len(), summary.number("returned"), summary.get("entries")), (6, 6, None));
    let paths: Vec<&str> = events.iter().map(|event| event.text("path")).collect();
    assert_eq!(paths, all.texts("entries", "path"));

    // The variable is for those who never want anything else, and a flag still counts for more. Of several flags, the last one does.
    let run = |args: &[&str], mode: &str| Dz::new(&dir.0, &[&["info", "a.zip"], args].concat()).env("DZ_OUTPUT", mode).run().expect(0);
    assert_eq!(run(&[], "json").json().text("format"), "zip");
    assert_eq!(run(&[], "NDJSON").events().1.text("format"), "zip");
    assert!(run(&["--text"], "json").text().starts_with("Archive: "));
    assert_eq!(run(&["--text", "--ndjson", "--json"], "text").json().text("format"), "zip");
    assert!(run(&[], "").text().starts_with("Archive: "));
    assert!(run(&["--text"], "xml").text().starts_with("Archive: "));
    let wrong = Dz::new(&dir.0, &["info", "a.zip"]).env("DZ_OUTPUT", "xml").run().expect(2);
    assert!(wrong.stdout.is_empty() && wrong.stderr.contains("DZ_OUTPUT") && wrong.stderr.contains("[USAGE]"), "{}", wrong.stderr);
}

#[test]
fn errors_are_answers_as_well() {
    let dir = TempDir::new("cli-errors");
    dir.write("text.txt", "nothing but text");
    for (args, code, name) in [
        (&["nope"][..], 2, "USAGE"), (&["list"], 2, "USAGE"), (&["list", "a.zip", "--nope"], 2, "USAGE"), (&["list", "a.zip", "--limit", "many"], 2, "USAGE"),
        (&["list", "a.zip", "--limit", "+2"], 2, "USAGE"), (&["list", "a.zip", "--offset=-1"], 2, "USAGE"), (&["create", "a.zip", "text.txt", "--threads", "+2"], 2, "USAGE"),
        (&["list", "a.zip", "--files-only", "--dirs-only"], 2, "USAGE"), (&["list", "a.zip", "b.zip"], 2, "USAGE"), (&["schema", "nope"], 2, "USAGE"),
        (&["list", "a.zip"], 3, "FILE_NOT_FOUND"), (&["list", "*.zip"], 3, "FILE_NOT_FOUND"), (&["list", "text.txt"], 3, "NOT_ARCHIVE"), (&["list", "."], 3, "NOT_ARCHIVE"),
        (&["extract", "nope.7z"], 3, "FILE_NOT_FOUND"), (&["test", "nope.7z"], 3, "FILE_NOT_FOUND"), (&["search", "nope", "a"], 3, "FILE_NOT_FOUND"),
    ] {
        let value = json(&dir.0, args);
        assert_eq!((value.text("error.code"), value.number("error.exit_code")), (name, code), "{args:?}");
        // Everybody gets the same number, and nothing is on the standard output that is no result.
        let text = dz(&dir.0, args).expect(code as i32);
        assert!(text.stdout.is_empty() && text.stderr.contains(&format!("[{name}]")), "{args:?}: {}", text.stderr);
        let (events, _) = dz(&dir.0, &[args, &["--ndjson"]].concat()).expect(code as i32).events();
        assert!(events.is_empty(), "{args:?}");
    }
    assert!(json(&dir.0, &["lsit", "a.zip"]).text("error.hint").contains("list"));
    assert!(json(&dir.0, &["list", "*.zip"]).text("error.hint").contains("Wildcards"));
    assert!(json(&dir.0, &["create", "a.zip"]).text("error.hint").contains("<inputs...>"));
    // Something that looks like a flag can be named as well.
    assert_eq!(dz(&dir.0, &["list", "--json", "--", "--nope"]).json().text("error.code"), "FILE_NOT_FOUND");
    let korean = dz(&dir.0, &["list", "a.zip", "--lang", "ko", "--json"]).json();
    assert!(korean.text("error.message").starts_with("압축파일을 열지 못했습니다"), "{korean:?}");
}

/// Even if the arguments make no sense, the answer has the form that was asked for. What is only a value has no say in that.
#[test]
fn a_value_is_no_flag() {
    let dir = TempDir::new("cli-guess");
    dir.write("a.zip", RawZip::default().file("a.txt", "a").build());
    let error = |args: &[&str]| {
        let value = dz(&dir.0, args).json();
        (value.at("command").clone(), value.text("error.code").to_string())
    };
    let list = Value::Text("list".into());
    assert_eq!(error(&["--json", "list", ".", "--glob", "--text", "--limit", "invalid"]), (list.clone(), "USAGE".to_string()));
    assert_eq!(error(&["--json", "--", "list", "."]), (list.clone(), "NOT_ARCHIVE".to_string()));
    assert_eq!(error(&["--json", "--", "list", ".", "--text"]), (list, "USAGE".to_string()));
    assert_eq!(error(&["--json", "info", "a.zip", "--codec", "list", "--nope"]), (Value::Text("info".into()), "USAGE".to_string()));
    // The other way round, nobody has asked for JSON.
    assert!(dz(&dir.0, &["list", ".", "--glob", "--json", "--limit", "invalid"]).expect(2).stdout.is_empty());
    // The language as well, whether the arguments make sense or not. What Windows has to say comes in its own.
    for more in [&[][..], &["--nope"]] {
        let english = dz(&dir.0, &[&["info", "nope.zip", "--password", "--lang=ko", "--lang", "en"], more].concat());
        assert!(english.code != 0 && english.stderr.lines().next().unwrap().is_ascii(), "{}", english.stderr);
        let korean = dz(&dir.0, &[&["info", "nope.zip", "--lang", "ko", "--password", "--lang=en"], more].concat());
        assert!(korean.code != 0 && !korean.stderr.lines().next().unwrap().is_ascii(), "{}", korean.stderr);
    }
}

/// Programs rely on the types, so they have to be written in a way that can be compared with the answers, and that is done in every test.
#[test]
fn the_types_in_the_schema_mean_something() {
    for command in schema().list("commands") {
        let name = command.text("name");
        for what in ["result", "events"] {
            command.at(what).keys().iter().for_each(|field| drop(shape(name, what, field)));
        }
        // Wherever it says how many there are, there is a list of them.
        let fields = command.at("result").keys();
        for list in fields.iter().filter(|field| fields.contains(&format!("{field}_total").as_str())) {
            assert!(matches!(shape(name, "result", list), Shape::List(_)), "{name} {list}");
        }
        assert!(command.at("events").keys().iter().all(|event| matches!(shape(name, "events", event), Shape::Map(..))), "{name}");
    }

    let problem = |shape: &str, value: &str| Shape::parse(shape).unwrap().problem(&Value::parse(value).unwrap());
    for (shape, value) in [
        ("integer|null (bytes)", "3"), ("integer|null", "null"), ("number", "0.5"), ("\"a\"|\"b\"", "\"b\""), ("[string] (at most 100; see there)", "[]"), ("[{a: integer, b?: bool}]", r#"[{"a": 1}, {"b": true, "a": 2}]"#),
        ("{a, ...}", r#"{"a": [1], "other": 1}"#), ("[string|null (UTC, or nothing)]", r#"["x", null]"#),
    ] {
        assert_eq!(problem(shape, value), None, "{shape} {value}");
    }
    for (shape, value) in [
        ("integer", "0.5"), ("integer", "\"1\""), ("string|null", "1"), ("\"a\"|\"b\"", "\"c\""), ("[string]", "\"a\""), ("[string]", r#"["a", 1]"#), ("{a: integer}", "[]"), ("{a: integer}", "{}"), ("{a: integer}", r#"{"a": 1, "b": 1}"#),
        ("[{a: {b: bool}}]", r#"[{"a": {"b": null}}]"#),
    ] {
        assert!(problem(shape, value).is_some(), "{shape} {value}");
    }
    for wrong in ["text", "[string", "{a: string", "string string", "", "integer (", "{}"] {
        assert!(Shape::parse(wrong).is_err(), "{wrong}");
    }
    // This is what it was once: the list was described as one of its entries.
    let dir = TempDir::new("cli-types");
    dir.write("a.zip", RawZip::default().file("a.txt", "a").build());
    let entries = json(&dir.0, &["list", "a.zip"]).at("entries").clone();
    assert!(shape("list", "events", "entry").problem(&entries).is_some() && shape("list", "result", "entries").problem(&entries).is_none());
}

#[test]
fn the_schema_describes_everything() {
    let dir = TempDir::new("cli-schema");
    let schema = schema();
    let names = schema.texts("commands", "name");
    assert_eq!(names, ["schema", "info", "list", "read", "search", "extract", "create", "test", "rename"]);
    let exits: Vec<u64> = schema.list("exit_codes").iter().map(|exit| exit.number("code")).collect();
    assert_eq!(exits, [0, 1, 2, 3, 4, 5, 6, 7, 8, 130]);
    assert_eq!((schema.text("version"), schema.flag("codec_loaded"), schema.text("codec_source")), (env!("CARGO_PKG_VERSION"), true, "builtin"));
    let formats = schema.texts("formats.read", "name");
    assert!(["zip", "7z", "Rar5", "tar", "gzip"].iter().all(|name| formats.iter().any(|known| known == name)) && !formats.contains(&"PE".into()), "{formats:?}");
    assert_eq!(schema.texts("output_modes", "name"), ["text", "json", "ndjson"]);
    assert_eq!(schema.texts("environment", "name"), ["DZ_OUTPUT", "DZ_CODEC_PATH"]);
    let extract = about("extract");
    let on_conflict = extract.list("flags").iter().find(|flag| flag.text("name") == "--on-conflict").unwrap();
    assert_eq!((on_conflict.text("type"), on_conflict.text("default"), on_conflict.list("choices").len()), ("choice", "fail", 4));
    assert!(schema.texts("global_flags", "name").contains(&"--no-codec".to_string()));

    // However somebody asks for it.
    assert_eq!(dz(&dir.0, &["--help", "--json"]).expect(0).json().texts("commands", "name"), names);
    let one = dz(&dir.0, &["extract", "--help", "--json"]).expect(0).json();
    assert_eq!((one.text("command"), one.texts("commands", "name")), ("extract", vec!["extract".to_string()]));
    assert_eq!(json(&dir.0, &["schema", "extract"]).at("commands"), one.at("commands"));
    // Nobody reads this as text, so it is JSON in any case.
    let text = dz(&dir.0, &["schema"]).expect(0);
    assert_eq!(Value::parse(text.text()).unwrap().at("commands"), schema.at("commands"));
    assert!(text.text().lines().count() > 100);

    // The help comes from the same table, and every example in it can be understood.
    for name in &names {
        let help = dz(&dir.0, &[name, "--help"]).expect(0);
        for flag in about(name).list("flags") {
            assert!(help.text().contains(flag.text("name")), "{name}: {flag:?}");
        }
        for example in about(name).list("examples") {
            let Value::Text(example) = example else { panic!() };
            let words: Vec<&str> = example.split(' ').skip(1).map(|word| word.trim_matches('"')).collect();
            assert!(!words.is_empty());
            let answer = dz(&dir.0, &[&words[..], &["--json"]].concat());
            let is_understood = answer.code == 0 || Value::parse(answer.text().lines().last().unwrap()).unwrap().text("error.message").contains("ZIP_PASSWORD") || answer.code != 2;
            assert!(is_understood || example.contains("--password-env"), "{example}: {}", answer.text());
        }
    }
}

#[test]
fn help_and_version_need_nothing() {
    let dir = TempDir::new("cli-help");
    for args in [&["--help"][..], &["-h"], &["list", "-h"], &["--help", "extract"]] {
        let run = dz(&dir.0, args).expect(0);
        assert!(run.text().contains("Usage") && run.stderr.is_empty(), "{args:?}");
    }
    assert!(dz(&dir.0, &["--help", "--lang", "ko"]).expect(0).text().contains("사용법"));
    let version = dz(&dir.0, &["-V"]).expect(0);
    assert!(version.text().starts_with(&format!("dz {}\n", env!("CARGO_PKG_VERSION"))) && version.text().contains("zlib-rs"), "{}", version.text());
    assert_eq!(dz(&dir.0, &["-V", "--json"]).expect(0).json().text("version"), env!("CARGO_PKG_VERSION"));
    // Without anything, there is the same help, but not as a result.
    let nothing = dz(&dir.0, &["--lang", "en"]);
    assert_eq!((nothing.code, nothing.stdout.len()), (2, 0));
    let nothing = command(&dir.0, &[]).args(Vec::<&str>::new()).output().unwrap();
    assert!(nothing.status.code() == Some(2) && nothing.stdout.is_empty() && !nothing.stderr.is_empty());
}

/// Whoever reads the first lines and goes away has what they wanted.
#[test]
fn nobody_has_to_read_to_the_end() {
    let dir = TempDir::new("cli-pipe");
    let mut zip = RawZip::default();
    for number in 0..20_000 {
        zip = zip.file(&format!("folder/file number {number}.txt"), "");
    }
    dir.write("many.zip", zip.build());
    for mode in ["--text", "--ndjson"] {
        let mut child = command(&dir.0, &["list", "many.zip", "--limit", "0", mode]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut start = [0; 100];
        child.stdout.take().unwrap().read_exact(&mut start).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.code() == Some(0) && out.stderr.is_empty(), "{mode}: {out:?}");
    }
}

#[test]
fn quiet_still_tells_what_matters() {
    let dir = TempDir::new("cli-quiet");
    pack(&dir, "a.zip", &[]);
    let run = dz(&dir.0, &["extract", "a.zip", "-o", "out", "-q"]).expect(0);
    assert!(run.stdout.is_empty() && run.stderr.is_empty());
    assert!(dz(&dir.0, &["extract", "a.zip", "-o", "out", "-q"]).expect(6).stderr.contains("[CONFLICT]"));
    assert!(dz(&dir.0, &["list", "a.zip", "-q"]).expect(0).text().contains("a.txt"));
    let (events, _) = dz(&dir.0, &["test", "a.zip", "-q", "--ndjson"]).expect(0).events();
    assert!(events.is_empty());
}

// ---- the codec ----

/// Nothing lies next to the program, and it still has the fast one.
#[test]
fn the_codec_is_built_in() {
    let dir = TempDir::new("cli-codec");
    let program = std::path::Path::new(env!("CARGO_BIN_EXE_dz")).parent().unwrap();
    assert!(!program.join("dz-codec.dll").exists() && !program.join("components").exists());
    let told = |args: &[&str]| {
        let value = dz(&dir.0, &[&["schema", "--json"], args].concat()).expect(0).json();
        (value.flag("codec_loaded"), value.text("codec_source").to_string())
    };
    assert_eq!(told(&[]), (true, "builtin".to_string()));
    assert_eq!(told(&["--no-codec"]), (false, "none".to_string()));
    assert_eq!(json(&dir.0, &["schema", "--codec", "x.dll", "--no-codec"]).text("error.code"), "USAGE");

    // Both of them can read what the other one has written, also in pieces that several threads make of a large file.
    write_source(&dir);
    let large: Vec<u8> = (0..1_500_000u32).flat_map(|i| (i / 7 % 1000).to_le_bytes()).collect();
    dir.write("src/large.bin", &large);
    dir.write("src/noise.bin", noise(300_000, 7));
    dz(&dir.0, &["create", "with.zip", "src", "--level", "normal", "--verify"]).expect(0);
    dz(&dir.0, &["create", "without.zip", "src", "--level", "normal", "--verify", "--no-codec"]).expect(0);
    let archive = |name: &str| std::fs::read(dir.path(name)).unwrap();
    // Otherwise it was not used at all.
    assert_ne!(archive("with.zip"), archive("without.zip"));
    for (number, (name, flags)) in [("with.zip", &[][..]), ("with.zip", &["--no-codec"]), ("without.zip", &[])].into_iter().enumerate() {
        dz(&dir.0, &[&["test", name], flags].concat()).expect(0);
        let out = format!("out{number}");
        dz(&dir.0, &[&["extract", name, "--layout", "flat", "-o", &out], flags].concat()).expect(0);
        for file in dir.files().iter().filter(|file| file.starts_with("src/")) {
            assert!(std::fs::read(dir.path(&out).join(file)).unwrap() == std::fs::read(dir.path(file)).unwrap(), "{name} {flags:?} {file}");
        }
    }
}

#[test]
fn a_codec_from_a_file_takes_the_place_of_the_built_in_one() {
    let dir = TempDir::new("cli-codec-file");
    let library = dll().to_str().unwrap();
    let told = |value: &Value| (value.flag("codec_loaded"), value.text("codec_source").to_string());
    assert_eq!(told(&json(&dir.0, &["schema", "--codec", library])), (true, "external".to_string()));
    let by_variable = |path: &str, more: &[&str]| Dz::new(&dir.0, &[&["schema", "--json"], more].concat()).env("DZ_CODEC_PATH", path).run().expect(0).json();
    assert_eq!(told(&by_variable(library, &[])), (true, "external".to_string()));
    assert_eq!(told(&by_variable(library, &["--no-codec"])), (false, "none".to_string()));
    write_source(&dir);
    dz(&dir.0, &["create", "a.zip", "src", "--verify", "--codec", library]).expect(0);
    dz(&dir.0, &["test", "a.zip"]).expect(0);

    // What is asked for on the command line has to work. The variable may be out of date.
    let text = dir.write("text.dll", "no library");
    for path in [text.to_str().unwrap(), "missing.dll"] {
        assert_eq!(json(&dir.0, &["list", "a.zip", "--codec", path]).text("error.code"), "CODEC_NOT_LOADED");
        let fallen_back = by_variable(path, &[]);
        assert_eq!((told(&fallen_back), fallen_back.list("warnings").len()), ((true, "builtin".to_string()), 1));
    }

    // Whatever happens to be in the current folder is not loaded because of the variable. On the command line, somebody has typed it here.
    std::fs::copy(dll(), dir.path("own.dll")).unwrap();
    for path in ["own.dll", ".\\own.dll"] {
        let fallen_back = by_variable(path, &[]);
        assert_eq!((told(&fallen_back), fallen_back.list("warnings").len()), ((true, "builtin".to_string()), 1), "{path}");
        assert_eq!(told(&json(&dir.0, &["schema", "--codec", path])), (true, "external".to_string()), "{path}");
    }
    let absolute = by_variable(dir.path("own.dll").to_str().unwrap(), &[]);
    assert!(told(&absolute) == (true, "external".to_string()) && absolute.get("warnings").is_none());
}

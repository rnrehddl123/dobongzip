//! 도봉집: archives and pictures in one place.

// Without this, a console window would open together with the program.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod archivesearch;
mod captions;
mod chan;
mod chrome;
mod codec;
mod columns;
mod comic;
mod command;
mod compress;
mod concat;
mod concatform;
mod config;
mod containers;
mod content;
mod convert;
mod convertform;
mod crash;
mod crop;
mod deck;
mod decode;
mod dragdrop;
mod drawing;
mod edit;
mod encode;
mod epub;
mod exif;
mod facts;
mod factsview;
mod filminfo;
mod explorer;
mod ffmpeg;
mod flip;
mod forms;
mod gfx;
mod gifjoin;
mod home;
mod icons;
mod imageinfo;
mod inflate;
mod infoform;
mod job;
mod jobview;
mod json;
mod keep;
mod keyrows;
mod licenses;
mod loader;
mod loopback;
mod markup;
mod marquee;
mod measure;
mod media;
mod mediaform;
mod mountain;
mod novel;
mod opening;
mod options;
mod pages;
mod pairs;
mod paper;
mod partsform;
mod pdf;
mod place;
mod playback;
mod player;
mod polish;
mod portable;
mod printer;
mod prompts;
mod reach;
mod reader;
mod recipe;
mod registry;
mod renameform;
mod session;
mod settings;
mod setup;
mod setupform;
mod shelf;
mod shell;
mod shortcuts;
#[cfg(debug_assertions)]
mod shots;
mod sidebar;
mod sorting;
mod start;
mod stills;
mod store;
mod stream;
mod subtitle;
mod style;
mod styles;
mod task;
mod taskbar;
mod theme;
mod toolbar;
mod tree;
mod typeface;
mod typeset;
mod ui;
mod update;
mod updateform;
mod viewer;
mod window;

fn main() {
    crash::watch();
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let order = start::Order::parse(&arguments);
    // Another program is waiting for the answer, and nothing else may come of that: no window, no settings and no files.
    if order == start::Order::Capabilities {
        return start::tell_capabilities(&mut std::io::stdout());
    }
    if let Err(error) = portable::start() {
        config::Language::System.apply();
        crash::give_up(&portable::undecided(&error));
    }
    unsafe { windows::Win32::System::Ole::OleInitialize(None).unwrap() };
    #[cfg(debug_assertions)]
    if draw_samples(&arguments) {
        media::shutdown();
        return gfx::shutdown();
    }
    // The folder with the file that was double-clicked is the current one, and could be neither renamed nor deleted
    // while this program runs.
    if let Some(folder) = shell::known_folder(&windows::Win32::UI::Shell::FOLDERID_System) {
        let _ = std::env::set_current_dir(folder);
    }
    session::clean_up_old();
    setup::clean_up_old();
    if let Some(library) = registry::read_string(config::KEY, "Engine").filter(|l| !l.is_empty()) {
        dz_engine::use_library(portable::to_path(&library));
    }
    // A library that is loaded cannot be deleted, and this one is about to remove the program.
    if !matches!(order, start::Order::Uninstall { .. }) {
        update::load_bundled_codec();
    }
    let config = config::Config::load();
    window::set_theme(config.theme);
    window::set_design(config.design);
    config.language.apply();
    order.run();
    window::run_loop();
    media::shutdown();
    gfx::shutdown();
    session::wait_for_others();
    session::tidy();
}

/// Pictures of the windows for looking at the design, and the icons for `build.rs`.
#[cfg(debug_assertions)]
fn draw_samples(arguments: &[std::ffi::OsString]) -> bool {
    let words: Vec<_> = arguments.iter().map(|a| a.to_string_lossy()).collect();
    let words: Vec<&str> = words.iter().map(|w| w.as_ref()).collect();
    // For looking at the other language.
    dz_engine::lang::set_english(std::env::var("DOBONGZIP_LANGUAGE").is_ok_and(|language| language == "en"));
    match words.as_slice() {
        ["--shots", folder, rest @ ..] => {
            if let Err(error) = shots::Order::parse(rest).map(|order| order.run(folder.as_ref())) {
                eprintln!("{error}");
                std::process::exit(2);
            }
        }
        ["--leaf", folder, books @ ..] => books.iter().for_each(|book| shots::leaf(book.as_ref(), folder.as_ref())),
        ["--icons", folder] => icons::write_all(folder.as_ref()).unwrap(),
        ["--try-update", version] => {
            if !update::try_from(version) {
                std::process::exit(1);
            }
        }
        // Brings the font to another place than its own.
        ["--try-font", file] => update::bring_font(file.as_ref(), &Default::default()).unwrap(),
        // For trying the context menu without installing anything.
        ["--menu-lines"] => {
            let exe = std::env::current_exe().unwrap();
            explorer::menu(&exe.to_string_lossy(), true).0.iter().for_each(|l| println!("{}\t{}\t{}", l.key, l.name, l.value));
        }
        _ => return false,
    }
    true
}

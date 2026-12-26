//! `extract <archive> <folder> [password]`: extracts into <folder> and reports the speed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use dz_engine::extract::{extract, ExtractOptions, Layout};
use dz_engine::{Archive, OpenOptions};

fn main() {
    let mut args = std::env::args().skip(1);
    let (path, folder) = (PathBuf::from(args.next().unwrap()), PathBuf::from(args.next().unwrap()));
    let start = Instant::now();
    let archive = match Archive::open(Path::new(&path), &OpenOptions { password: args.next(), ..Default::default() }) {
        Ok(archive) => archive,
        Err(e) => return println!("open: {e:?}"),
    };
    let opened = start.elapsed().as_secs_f64();
    let options = ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(&folder) };
    match extract(&archive, &options, &Arc::default()) {
        Ok(outcome) => {
            let time = start.elapsed().as_secs_f64();
            println!(
                "ok: {} files, {} failures, {} skipped, {} kept, {:.1} MB, open {opened:.2} s, total {time:.2} s, {:.0} MB/s",
                outcome.files,
                outcome.failures.len(),
                outcome.skipped.len(),
                outcome.kept.len(),
                outcome.bytes as f64 / 1048576.0,
                outcome.bytes as f64 / 1048576.0 / time
            );
            for p in outcome.failures.iter().chain(&outcome.skipped).take(5) {
                println!("  {} ({})", p.path, p.reason);
            }
        }
        Err(e) => println!("extract: {e:?}"),
    }
}

//! Lists the formats of the embedded engine, or the contents of an archive: `list [file] [password]`.

use std::path::Path;

use dz_engine::sevenzip::Library;
use dz_engine::{Archive, OpenOptions};

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        for f in &Library::get().unwrap().formats {
            let extensions: Vec<_> = f.extensions.iter().map(|(e, _)| e.as_str()).collect();
            println!("{:<10} {}", f.name, extensions.join(" "));
        }
        return;
    };
    match Archive::open(Path::new(&path), &OpenOptions { password: args.next(), ..Default::default() }) {
        Ok(a) => {
            let i = &a.info;
            println!(
                "{} handler={} items={} solid={} encrypted={}/{} volumes={} missing={:?} damaged={} page={:?}",
                i.format, i.handler_name(), i.items.len(), i.solid, i.encrypted, i.headers_encrypted, i.volumes.len(), i.missing_volume, i.damaged, i.code_page
            );
            for item in i.items.iter().take(12) {
                println!("  {:>10} {} {:?} {}{}", item.size.unwrap_or(0), item.path, item.link, item.method, if item.encrypted { " *" } else { "" });
            }
        }
        Err(e) => println!("error: {e:?}"),
    }
}

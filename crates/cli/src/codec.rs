//! The fast Deflate for ZIP files. It is built in, so no other file is needed. Whoever wants can have another one from a `dz-codec.dll`, or
//! none at all, and then 7-Zip does everything.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use dz_engine::codec::{is_loaded, use_builtin, use_codec, Functions};
use dz_engine::lang::tr;
use dz_engine::{trf, Error};

use crate::args::Args;
use crate::failure::{self, Failure};
use crate::output::Output;

/// Everything that [`source`] can say.
pub const SOURCES: [&str; 3] = ["builtin", "external", "none"];

static SOURCE: OnceLock<&str> = OnceLock::new();

/// Where the codec of this run comes from.
pub fn source() -> &'static str {
    SOURCE.get().copied().filter(|_| is_loaded()).unwrap_or(SOURCES[2])
}

/// Has to come before everything that the engine does. The file on the command line is the only one that has to work.
pub fn load(args: &Args, output: &Output) -> Result<(), Failure> {
    args.forbid_both("--codec", "--no-codec")?;
    if let Some(own) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
        // The library of 7-Zip may be there, and then it does not have to be written anywhere.
        dz_engine::set_bundle_dir(own.join("components"));
    }
    if args.has("--no-codec") {
        return Ok(());
    }
    let full = |path: PathBuf| std::path::absolute(&path).unwrap_or(path);
    if let Some(path) = args.path("--codec").map(full) {
        use_codec(&path).map_err(|e| {
            let hint = tr("--codec 없이 실행하면 내장 코덱을 씁니다.", "Without --codec, the one that is built in is used.");
            Failure::new(failure::CODEC_NOT_LOADED, e.to_string()).hint(hint).with("path", &path)
        })?;
        let _ = SOURCE.set(SOURCES[1]);
        return Ok(());
    }
    if let Some(path) = std::env::var_os("DZ_CODEC_PATH").filter(|path| !path.is_empty()).map(PathBuf::from) {
        // Otherwise it would be another library in every folder that somebody runs this in.
        let used = if path.is_absolute() { use_codec(&path) } else { Err(Error::Other(trf!("전체 경로가 아닙니다: {}", "This is no absolute path: {}", path.display()))) };
        match used {
            Ok(()) => {
                let _ = SOURCE.set(SOURCES[1]);
                return Ok(());
            }
            Err(e) => output.warn(trf!("DZ_CODEC_PATH 대신 내장 코덱을 씁니다. {e}", "Using the built-in codec instead of DZ_CODEC_PATH. {e}")),
        }
    }
    let functions = Functions {
        version: dz_codec::dz_codec_version,
        deflate_new: dz_codec::dz_deflate_new,
        deflate_chunk: dz_codec::dz_deflate_chunk,
        deflate_free: dz_codec::dz_deflate_free,
        inflate_new: dz_codec::dz_inflate_new,
        inflate_reset: dz_codec::dz_inflate_reset,
        inflate_step: dz_codec::dz_inflate_step,
        inflate_free: dz_codec::dz_inflate_free,
    };
    // These are the very functions that are meant there.
    unsafe { use_builtin(functions) }?;
    let _ = SOURCE.set(SOURCES[0]);
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Two manifests name the same library for the same source. Nobody should update one of them and forget the other.
    #[test]
    fn the_codec_is_the_same_in_the_dll_and_in_here() {
        let line = |manifest: &'static str| manifest.lines().find(|line| line.starts_with("zlib-rs")).unwrap();
        assert_eq!(line(include_str!("../../codec/Cargo.toml")), line(include_str!("../../codec-static/Cargo.toml")));
        let version = |lock: &str| {
            let lock = lock.replace("\r\n", "\n");
            lock.split("\n\n").find(|part| part.contains("name = \"zlib-rs\"")).unwrap().lines().find(|line| line.starts_with("version")).unwrap().to_string()
        };
        assert_eq!(version(include_str!("../../codec/Cargo.lock")), version(include_str!("../../../Cargo.lock")));
    }
}

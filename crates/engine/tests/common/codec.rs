/// The codec for tests: the one that DZ_CODEC_DLL names. Without that, it gets built next to everything else that belongs to
/// them. The tests in `src/codec.rs` include this file as well.
pub fn dll() -> &'static std::path::Path {
    use std::path::{Path, PathBuf};
    static DLL: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DLL.get_or_init(|| {
        if let Some(path) = std::env::var_os("DZ_CODEC_DLL").filter(|path| !path.is_empty()) {
            return path.into();
        }
        let program = std::env::current_exe().unwrap();
        let profile = program.ancestors().find(|p| p.file_name().is_some_and(|n| n == "debug" || n == "release")).unwrap();
        let target = profile.with_file_name("dz-codec");
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).with_file_name("codec").join("Cargo.toml");
        let cargo = std::env::var_os("CARGO").unwrap_or("cargo".into());
        let mut build = std::process::Command::new(cargo);
        build.args(["build", "--release", "--locked", "--offline", "--manifest-path"]).arg(&manifest).arg("--target-dir").arg(&target);
        let built = build.output().unwrap();
        let said = String::from_utf8_lossy(&built.stderr);
        assert!(built.status.success(), "Without a network, \"cargo fetch\" has to come first for {}.\n{said}", manifest.display());
        target.join("release").join("dz_codec.dll")
    })
}

use std::{env, fs, path::PathBuf};

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo provides target OS");
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").expect("Cargo provides target architecture");
    let (library_name, rpath) = match target_os.as_str() {
        "linux" => ("libsteam_api.so", Some("-Wl,-rpath,$ORIGIN")),
        "macos" => ("libsteam_api.dylib", Some("-Wl,-rpath,@loader_path")),
        "windows" if target_arch == "x86" => ("steam_api.dll", None),
        "windows" => ("steam_api64.dll", None),
        _ => panic!("Vapor Steam provider has no runtime rule for target OS {target_os}"),
    };

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR"));
    let profile_dir = out_dir
        .ancestors()
        .find(|candidate| candidate.join("build").is_dir())
        .expect("Cargo target profile directory exists");
    let source = env::var_os("DEP_STEAM_API_LIB_DIR")
        .map(PathBuf::from)
        .map(|directory| directory.join(library_name))
        .filter(|path| path.is_file())
        .or_else(|| {
            let build_dir = profile_dir.join("build");
            let mut candidates = fs::read_dir(build_dir)
                .ok()?
                .filter_map(Result::ok)
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("steamworks_sys-") || name.starts_with("steamworks-sys-")
                })
                .map(|entry| entry.path().join("out").join(library_name))
                .filter(|path| path.is_file());
            let source = candidates.next()?;
            candidates.next().is_none().then_some(source)
        })
        .unwrap_or_else(|| {
            panic!(
                "Steamworks redistributable {library_name} is unavailable through Cargo metadata or its unique steamworks-sys build output"
            )
        });
    if !source.is_file() {
        panic!("Steamworks redistributable is missing from {}", source.display());
    }

    let destination = profile_dir.join(library_name);
    fs::copy(&source, &destination).unwrap_or_else(|error| {
        panic!(
            "could not stage {} beside the Steam provider: {error}",
            source.display()
        )
    });
    println!("cargo:rerun-if-changed={}", source.display());

    if let Some(rpath) = rpath {
        println!("cargo:rustc-link-arg-bin=vapor-steam-provider={rpath}");
    }
}

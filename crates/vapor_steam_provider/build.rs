use std::{env, fs, path::PathBuf};

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo provides target OS");
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").expect("Cargo provides target architecture");
    let target = env::var("TARGET").expect("Cargo provides target triple");
    let profile = env::var("PROFILE").expect("Cargo provides build profile");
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
    let mut build_dirs = vec![profile_dir.join("build")];
    if let Some(target_root) = profile_dir.parent() {
        build_dirs.push(target_root.join(&target).join(&profile).join("build"));
        build_dirs.push(target_root.join(&profile).join(&target).join("build"));
        if let Some(cargo_target_root) = target_root.parent() {
            build_dirs.push(cargo_target_root.join(&profile).join("build"));
        }
    }
    build_dirs.push(profile_dir.join(&target).join("build"));
    let source = find_steamworks_redistributable(&build_dirs, library_name)
        .unwrap_or_else(|| panic!("Steamworks redistributable {library_name} is missing; searched {:?}", build_dirs));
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

fn find_steamworks_redistributable(
    build_dirs: &[PathBuf],
    file_name: &str,
) -> Option<PathBuf> {
    let mut directories = build_dirs
        .iter()
        .filter_map(|build_dir| fs::read_dir(build_dir).ok())
        .flat_map(|entries| entries.filter_map(Result::ok))
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("steamworks-sys-")
        })
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    directories.sort();
    directories
        .into_iter()
        .map(|directory| directory.join("out").join(file_name))
        .find(|path| path.is_file())
}

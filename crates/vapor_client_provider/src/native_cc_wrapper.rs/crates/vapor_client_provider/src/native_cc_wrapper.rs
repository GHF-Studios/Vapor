use std::{env, ffi::OsString, process::Command};

fn normalize_argument(argument: OsString) -> OsString {
    let Some(value) = argument.to_str() else {
        return argument;
    };
    let value = value
        .replace(r"\\?\UNC\", r"\\")
        .replace(r"\\?\", "");
    OsString::from(value)
}

fn main() {
    let Some(compiler) = env::var_os("VAPOR_NATIVE_C_COMPILER") else {
        eprintln!("Vapor native compiler wrapper is missing VAPOR_NATIVE_C_COMPILER");
        std::process::exit(1);
    };
    let status = Command::new(compiler)
        .args(env::args_os().skip(1).map(normalize_argument))
        .status();
    match status {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => {
            eprintln!("Vapor could not start its managed C compiler: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_argument;
    use std::ffi::OsString;

    #[test]
    fn strips_extended_drive_prefix_from_header_arguments() {
        assert_eq!(
            normalize_argument(OsString::from(r"-I\\?\D:\vapor\include")),
            OsString::from(r"-ID:\vapor\include")
        );
    }

    #[test]
    fn strips_extended_prefix_from_source_and_output_arguments() {
        assert_eq!(
            normalize_argument(OsString::from(r"\\?\D:\vapor\source.c")),
            OsString::from(r"D:\vapor\source.c")
        );
    }

    #[test]
    fn converts_extended_unc_prefix_to_normal_unc_path() {
        assert_eq!(
            normalize_argument(OsString::from(r"\\?\UNC\server\share\source.c")),
            OsString::from(r"\\server\share\source.c")
        );
    }

    #[test]
    fn leaves_normal_paths_unchanged() {
        let argument = OsString::from(r"-IC:\vapor\include");
        assert_eq!(normalize_argument(argument.clone()), argument);
    }
}

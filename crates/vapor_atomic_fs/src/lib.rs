//! Narrow platform boundary for filesystem transitions that must not replace
//! an existing destination.

#![deny(unsafe_op_in_unsafe_fn)]

use std::{io, path::Path};

/// Atomically moves a directory to a destination only when that destination
/// does not already exist.
pub fn rename_directory_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            source,
            rustix::fs::CWD,
            destination,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;

        // llvm-mingw ships the import archive as `libkernel32.a`. Keep the
        // name lowercase so case-sensitive hosts can resolve it while
        // cross-linking Windows targets.
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileW(existing_name: *const u16, new_name: *const u16) -> i32;
        }

        let source = source
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let destination = destination
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();

        // MoveFileW has no replace-existing mode: a raced-in file or directory
        // causes the operation to fail and remains untouched.
        // SAFETY: both inputs are NUL-terminated UTF-16 paths that remain
        // alive for the duration of the system call.
        let moved = unsafe { MoveFileW(source.as_ptr(), destination.as_ptr()) };
        if moved != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (source, destination);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no-replace directory activation is supported only on Linux and Windows",
        ))
    }
}

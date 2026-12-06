//! Единственная FFI-граница workspace: атомарное переименование без замены.
use std::io;
use std::path::Path;

/// Атомарно переносит файл/каталог на той же ФС, не заменяя существующий путь.
/// На неподдерживаемой ФС операция завершается ошибкой, без небезопасного fallback.
pub fn rename_no_replace(from: &Path, to: &Path) -> forgedb_core::Result<()> {
    native(from, to)
        .map_err(|source| forgedb_core::Error::io("rename_no_replace", Some(to.to_owned()), source))
}

#[cfg(target_os = "linux")]
fn native(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::{CString, c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renameat2(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }
    const AT_FDCWD: c_int = -100;
    const RENAME_NOREPLACE: c_uint = 1;
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: NUL-terminated strings remain alive, pointers are read-only;
    // AT_FDCWD and RENAME_NOREPLACE are Linux ABI constants.
    let result = unsafe {
        renameat2(
            AT_FDCWD,
            from.as_ptr(),
            AT_FDCWD,
            to.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn native(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_WRITE_THROUGH: u32 = 8;
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut units: Vec<_> = path.as_os_str().encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"));
        }
        units.push(0);
        Ok(units)
    }
    let from = wide(from)?;
    let to = wide(to)?;
    // SAFETY: both UTF-16 buffers are NUL-terminated and live throughout the call.
    // REPLACE_EXISTING and COPY_ALLOWED are deliberately absent.
    let result = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if result != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn native(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic no-replace rename unsupported",
    ))
}

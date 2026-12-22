//! Narrow Windows handle-information boundary for mutation safety.
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

#[repr(C)]
#[derive(Default)]
struct ByHandleFileInformation {
    attributes: u32,
    creation_time: [u32; 2],
    last_access_time: [u32; 2],
    last_write_time: [u32; 2],
    volume_serial: u32,
    size_high: u32,
    size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandle(
        handle: *mut c_void,
        information: *mut ByHandleFileInformation,
    ) -> i32;
}

fn information(file: &File) -> io::Result<ByHandleFileInformation> {
    let mut info = ByHandleFileInformation::default();
    // SAFETY: the File owns a live Windows HANDLE for this call. The output
    // is writable, initialized and has the documented C ABI layout.
    let result = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn identity(file: &File) -> io::Result<(u32, u32, u32)> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let info = information(file)?;
    if info.number_of_links != 1 || info.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "database file is linked or a reparse point",
        ));
    }
    Ok((
        info.volume_serial,
        info.file_index_high,
        info.file_index_low,
    ))
}

/// Check the actual mutable handle and the current path without following
/// a final-component reparse point. This does not secure untrusted parents.
pub(crate) fn validate_handle(file: &File, path: &Path) -> io::Result<()> {
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let opened = identity(file)?;
    let named = OpenOptions::new()
        .read(true)
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if opened != identity(&named)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "database file changed during open",
        ));
    }
    Ok(())
}

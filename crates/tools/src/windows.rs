//! Windows operations used by private tool output, shell state and MCP approval ledgers.
use std::{fs::File, io, path::Path};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_ALWAYS, OPEN_EXISTING,
};

pub(crate) fn private_file(path: &Path, create: bool) -> io::Result<File> {
    open(path, if create { OPEN_ALWAYS } else { OPEN_EXISTING })
}

pub(crate) fn create_new(path: &Path) -> io::Result<File> {
    open(path, CREATE_NEW)
}

fn open(path: &Path, disposition: u32) -> io::Result<File> {
    windows_security::create_file(
        path,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        disposition,
    )
}

pub(crate) fn temporary(dir: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().make_in(dir, create_new)
}

pub(crate) use windows_security::publish;

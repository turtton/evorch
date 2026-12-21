#![cfg(windows)]
use std::{
    fs::{self, File},
    io::Write,
    os::windows::fs::OpenOptionsExt,
};
use windows_security::{ensure_private, open_private, validate_private_file};
use windows_sys::Win32::Storage::FileSystem::*;

#[test]
fn protected_file_is_private_and_rejected_once_hard_linked() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("保護された ディレクトリ");
    ensure_private(&path).unwrap();
    ensure_private(&path).unwrap();
    let _pin = open_private(&path).unwrap();
    let path = path.join("child");
    windows_security::create_file(&path, FILE_GENERIC_WRITE, FILE_SHARE_READ, CREATE_NEW)
        .unwrap()
        .write_all(b"private")
        .unwrap();
    let child = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
        .unwrap();
    validate_private_file(&child).unwrap();
    fs::hard_link(&path, path.with_extension("link")).unwrap();
    assert_eq!(
        validate_private_file(&child).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
}

#[test]
fn a_file_cannot_be_adopted_as_a_private_directory() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("file");
    fs::write(&path, b"untouched").unwrap();
    assert!(ensure_private(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"untouched");
}

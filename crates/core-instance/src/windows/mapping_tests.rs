//! Qualify ProcessImageFileMapping before considering alternate targets.
//! The parent has to be distinguishable from the identical child PE.
use super::transfer;
use std::{
    ffi::OsString,
    fs::{self, File},
    io::Write,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::{
    Wdk::System::Threading::{NtQueryInformationProcess, ProcessImageFileMapping},
    Win32::{
        Foundation::{HANDLE, STATUS_NOT_SAME_OBJECT, WAIT_OBJECT_0},
        Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ},
        System::Threading::*,
    },
};

fn pin(path: &Path) -> File {
    File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .unwrap()
}

fn query(process: HANDLE, file: &File) -> i32 {
    let mut input = file.as_raw_handle();
    // SAFETY: the single HANDLE-sized input buffer is writable and both
    // handles are live. This class takes the file handle as input.
    unsafe {
        NtQueryInformationProcess(
            process,
            ProcessImageFileMapping,
            (&raw mut input).cast(),
            size_of_val(&input) as u32,
            null_mut(),
        )
    }
}

#[test]
fn only_the_predecessors_exact_file_matches() {
    let root = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let current = std::env::current_exe().unwrap();
    let child = root.path().join("identical copy.exe");
    let replacement = root.path().join("replacement.exe");
    fs::copy(&current, &child).unwrap();
    fs::copy(windows_security::system_powershell().unwrap(), &replacement).unwrap();
    let copy = pin(&child);
    assert!(fs::rename(&replacement, &child).is_err());
    let rights = PROCESS_QUERY_INFORMATION | PROCESS_SYNCHRONIZE;
    // SAFETY: duplicate our own pseudo-handle. Class 44 refused the
    // production limited-query mask. Qualify query-only access separately.
    let parent = transfer::duplicate(unsafe { GetCurrentProcess() }, rights).unwrap();
    let granted = windows_security::startup::granted_access(&parent).unwrap();
    assert_eq!(granted & !PROCESS_QUERY_LIMITED_INFORMATION, rights);
    let request = format!(
        "{},{}",
        transfer::number(&parent).unwrap(),
        std::process::id()
    );
    let args = [
        "--ignored".into(),
        "--exact".into(),
        "handoff::platform::mapping_tests::inspect_parent".into(),
        // Pass the inherited handle and expected PID as an unused libtest exclusion.
        "--skip".into(),
        request.into(),
    ];
    let process = transfer::launch(&child, &args, &[&parent]).unwrap();
    // SAFETY: the fixture owns the child process handle through the wait.
    let waited = unsafe { WaitForSingleObject(process.as_raw_handle(), 15_000) };
    if waited != WAIT_OBJECT_0 {
        // SAFETY: terminate only the test process we just launched.
        unsafe {
            TerminateProcess(process.as_raw_handle(), 1);
            assert_eq!(
                WaitForSingleObject(process.as_raw_handle(), 5_000),
                WAIT_OBJECT_0
            );
        }
        panic!("mapping fixture did not finish: {waited:x}");
    }
    let mut code = 1;
    // SAFETY: the process has terminated and output storage is writable.
    assert_ne!(
        unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) },
        0
    );
    assert_eq!(code, 0);
    drop(process);
    drop(copy);
    fs::rename(&replacement, &child).unwrap();
    let observed = fs::read_to_string(root.path().join("status")).unwrap();
    assert_eq!(
        observed,
        format!("0 {0:x} {0:x}", STATUS_NOT_SAME_OBJECT),
        "NTSTATUS for actual parent, identical child and different PE"
    );
}

#[test]
#[ignore = "invoked only by the parent fixture"]
fn inspect_parent() {
    let args = std::env::args().next_back().unwrap();
    let (raw, pid) = args.split_once(',').unwrap();
    let parent = raw.parse::<usize>().unwrap() as HANDLE;
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    // SAFETY: borrow the inherited query-only process handle. The OS
    // validates the handle and writes the path into the supplied buffer.
    unsafe {
        assert_eq!(GetProcessId(parent), pid.parse::<u32>().unwrap());
        assert_ne!(
            QueryFullProcessImageNameW(parent, 0, path.as_mut_ptr(), &mut len),
            0
        );
    }
    let name = PathBuf::from(OsString::from_wide(&path[..len as usize]));
    let current = std::env::current_exe().unwrap();
    let files = [
        pin(&name),
        pin(&current),
        pin(&current.with_file_name("replacement.exe")),
    ];
    let ids = files
        .each_ref()
        .map(|f| windows_security::identity(f).unwrap());
    assert_ne!(ids[0], ids[1]);
    assert_ne!(ids[0], ids[2]);
    assert_ne!(ids[1], ids[2]);
    let [actual, copy, other] = files.each_ref().map(|f| query(parent, f));
    let mut out = File::create_new(current.with_file_name("status")).unwrap();
    write!(out, "{actual:x} {copy:x} {other:x}").unwrap();
}

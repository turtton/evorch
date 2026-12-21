//! Disposable diagnostics for the pinned CI interpreter. Only run the
//! controls after a real failure. They cannot replace a failed assertion.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::ERROR_INVALID_PARAMETER,
    Security::{
        GetTokenInformation, TOKEN_GROUPS, TOKEN_QUERY, TokenCapabilities, TokenIsAppContainer,
        TokenIsLessPrivilegedAppContainer,
    },
    Storage::FileSystem::{
        FILE_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_READ, GetFinalPathNameByHandleW,
        VOLUME_NAME_DOS, VOLUME_NAME_NT,
    },
    System::{
        JobObjects::IsProcessInJob,
        LibraryLoader::*,
        Threading::{
            GetCurrentProcess, GetProcessMitigationPolicy, OpenProcessToken,
            ProcessImageLoadPolicy, ProcessSignaturePolicy,
        },
    },
};

pub(super) async fn diagnose(shell: &Shell, ledger: &SpawnLedger) {
    for (alias, name) in [
        ("@python-control", "image_access"),
        ("@python-control", "local_runtime"),
        ("@python-minimum", "system_dependencies"),
        ("@python-control", "application_directory"),
    ] {
        let command = json!([
            alias,
            "--ignored",
            "--exact",
            format!("python::loader::{name}"),
            "--test-threads=1",
            "--nocapture"
        ]);
        let before = ledger.child_stats();
        let result = shell
            .execute(json!({
                "command":format!("argv {command}"), "cwd":"試験","timeout_ms":9000
            }))
            .await;
        shell.drain_shell_jobs("").await.unwrap();
        let after = ledger.child_stats();
        assert_eq!(after.unconfirmed, 0);
        assert_eq!(after.registered, before.registered + 1);
        assert_eq!(after.reaped, before.reaped + 1);
        let output = result.unwrap();
        for line in output.content.lines().take(32) {
            if line.starts_with("exit_code:") || line.starts_with("control:") {
                eprintln!("LPAC {name}: {line}");
            }
        }
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

// The normal parent verifies its specific suspended LPAC, the child
// restriction and Job before resume. Never run an ignored control from
// the host test suite, even if explicitly selected.
fn restricted() -> Option<PathBuf> {
    let exe = std::env::current_exe().unwrap();
    if exe.file_name()?.to_str()? != "python.exe" {
        return None;
    }
    let mut token = null_mut();
    // SAFETY: success transfers one token handle with query access.
    assert_ne!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) },
        0
    );
    // SAFETY: this process owns the returned token.
    let _owner = unsafe { OwnedHandle::from_raw_handle(token) };
    for class in [TokenIsAppContainer, TokenIsLessPrivilegedAppContainer] {
        let mut value = 0u32;
        let mut used = 0;
        // SAFETY: these two token queries return a single DWORD.
        let ok =
            unsafe { GetTokenInformation(token, class, (&raw mut value).cast(), 4, &mut used) };
        // Some Windows builds do not expose class 46. The parent
        // always verifies effective restricted vs. ordinary package
        // access, including when this optional flag is unavailable.
        if ok == 0 {
            let error = io::Error::last_os_error();
            assert!(
                class == TokenIsLessPrivilegedAppContainer
                    && error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32),
                "token class {class}: {error}"
            );
            continue;
        }
        assert_eq!((value, used), (1, 4));
    }
    let mut capabilities = TOKEN_GROUPS::default();
    let mut used = 0;
    // SAFETY: zero capabilities fit this aligned, writable buffer.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenCapabilities,
            (&raw mut capabilities).cast(),
            size_of::<TOKEN_GROUPS>() as u32,
            &mut used,
        )
    };
    assert_ne!(ok, 0);
    assert!(used >= 4);
    assert_eq!(capabilities.GroupCount, 0);
    let mut member = 0;
    // SAFETY: process pseudo-handle and writable boolean output.
    assert_ne!(
        unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut member) },
        0
    );
    assert_ne!(member, 0);
    eprintln!("restricted control reached entry point");
    Some(exe)
}

fn verified(exe: &Path, minimum: bool) {
    // The launcher already pins all components through Job retirement.
    // Verify the independently known archive contents in the child too.
    for (name, hash) in [
        (
            "python314.dll",
            "b197419fe856549a3615d2040de386aca089b8c4a76905079dd2fed2bad528b4",
        ),
        (
            "python3.dll",
            "8077ff03aeee45e0c74e27be7444d5daab05912072446cd6a574fc7b95d81243",
        ),
        (
            "vcruntime140.dll",
            "d1f4225df2cd877dbf130d5668a021dce3f94118455ff5ec952061c30afc9ce7",
        ),
        (
            "vcruntime140_1.dll",
            "a7146c08f89fe5b04541ab507cdb59ff7b44534d4ba3c668a426c6450a03434e",
        ),
        (
            "python314._pth",
            "c072f04c5fe252dbd92c81972463cc71c7e04182f0651788b4b317073dc88ad7",
        ),
        (
            "python314.zip",
            "d0290f279047beb72b5fa10df41d20c7ea375bf0028bdd19454def713f9a2fd9",
        ),
    ] {
        if minimum && (name == "python3.dll" || name.starts_with("vcruntime")) {
            assert!(!exe.with_file_name(name).try_exists().unwrap());
            continue;
        }
        let data = fs::read(exe.with_file_name(name)).unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(data)), hash, "{name}");
    }
    eprintln!("control: verified");
}

fn last_error() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(-1)
}

#[test]
#[ignore = "private LPAC control"]
fn image_access() {
    let Some(exe) = restricted() else { return };
    verified(&exe, false);
    for kind in [ProcessSignaturePolicy, ProcessImageLoadPolicy] {
        let mut flags = 0u32;
        // SAFETY: each of these two read-only policy queries returns a DWORD.
        let ok = unsafe {
            GetProcessMitigationPolicy(GetCurrentProcess(), kind, (&raw mut flags).cast(), 4)
        };
        let error = if ok == 0 { last_error() } else { 0 };
        eprintln!("control: policy={kind} flags={flags} error={error}");
    }
    for name in ["python314.dll", "vcruntime140.dll"] {
        let file = fs::File::options()
            .access_mode(FILE_GENERIC_READ | FILE_EXECUTE)
            .share_mode(FILE_SHARE_READ)
            .open(exe.with_file_name(name));
        let file = match file {
            Ok(file) => file,
            Err(error) => {
                eprintln!("control: {name} open={:?}", error.raw_os_error());
                continue;
            }
        };
        let mut data = vec![0u16; 32768];
        for flags in [VOLUME_NAME_NT, VOLUME_NAME_DOS] {
            // SAFETY: live file and a writable buffer of this many UTF-16 units.
            let n = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    data.as_mut_ptr(),
                    data.len() as u32,
                    flags,
                )
            };
            let error = if n == 0 { last_error() } else { 0 };
            eprintln!("control: {name} executable=true final={flags} error={error}");
        }
    }
}

fn load(exe: &Path, name: &str, app_dir: bool) -> Option<windows_sys::Win32::Foundation::HMODULE> {
    let staged = exe.with_file_name(name);
    let path = wide(staged.as_os_str());
    let flags = if app_dir {
        LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
    } else {
        LOAD_LIBRARY_SEARCH_SYSTEM32
    };
    // SAFETY: fixed verified DLL in the pinned private application directory.
    // No PATH, project modules or user-supplied names. The module is retained
    // until this single-purpose test process exits.
    let module = unsafe { LoadLibraryExW(path.as_ptr(), null_mut(), flags) };
    if module.is_null() {
        eprintln!("control: {name} flags={flags} load={}", last_error());
        return None;
    }
    let mut actual = vec![0u16; 32768];
    // SAFETY: live module and writable UTF-16 buffer of the given length.
    let n =
        unsafe { GetModuleFileNameW(module, actual.as_mut_ptr(), actual.len() as u32) } as usize;
    assert!(n > 0 && n < actual.len());
    let actual = std::ffi::OsString::from_wide(&actual[..n]);
    let identity = |p: &Path| windows_security::identity(&fs::File::open(p).unwrap()).unwrap();
    let same = identity(&staged) == identity(Path::new(&actual));
    eprintln!("control: {name} flags={flags} loaded same_image={same}");
    same.then_some(module)
}

#[test]
#[ignore = "private LPAC control"]
fn local_runtime() {
    let Some(exe) = restricted() else { return };
    verified(&exe, false);
    let _module = load(&exe, "vcruntime140.dll", false);
}

#[test]
#[ignore = "private LPAC control"]
fn system_dependencies() {
    run(true);
}

#[test]
#[ignore = "private LPAC control"]
fn application_directory() {
    run(false);
}

fn run(minimum: bool) {
    let Some(exe) = restricted() else { return };
    verified(&exe, minimum);
    let Some(dll) = load(&exe, "python314.dll", !minimum) else {
        return;
    };
    // SAFETY: retained module and a static terminated symbol name.
    let main = unsafe { GetProcAddress(dll, c"Py_Main".as_ptr().cast()) }.expect("Py_Main");
    type Entry = unsafe extern "C" fn(i32, *mut *mut u16) -> i32;
    // SAFETY: the verified Windows x64 build exports the CPython main ABI.
    let entry = unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, Entry>(main) };
    eprintln!("control: resolved Py_Main");
    let mut args = [
        wide(exe.as_os_str()),
        wide(OsStr::new("-I")),
        wide(OsStr::new("-c")),
        wide(OsStr::new(
            "import sys, json; assert sys.flags.isolated and sys.flags.no_site; print('embedded',json.dumps([42]))",
        )),
    ];
    let mut argv = args
        .iter_mut()
        .map(|arg| arg.as_mut_ptr())
        .collect::<Vec<_>>();
    argv.push(null_mut());
    // SAFETY: four mutable, terminated UTF-16 strings and a final null.
    // No arguments or user code come from the invoking test process.
    let code = unsafe { entry(4, argv.as_mut_ptr()) };
    eprintln!("control: Py_Main={code}");
    assert_eq!(code, 0);
}

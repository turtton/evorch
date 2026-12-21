//! Disposable diagnostics for the pinned CI interpreter. Only run the
//! controls after a real failure. They cannot replace a failed assertion.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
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
    System::{
        JobObjects::IsProcessInJob,
        LibraryLoader::*,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

pub(super) async fn diagnose(shell: &Shell, ledger: &SpawnLedger) {
    let probe = |name: &str| {
        json!([
            "@python-control",
            "--ignored",
            "--exact",
            format!("python::loader::{name}"),
            "--test-threads=1",
            "--nocapture"
        ])
    };
    for command in [
        json!(["@python-test", "--version"]),
        json!([
            "@python-test",
            "-c",
            "import sys, json; print('loaded',sys.flags.isolated)"
        ]),
        json!(["@python-minimum", "--version"]),
        probe("system_imports"),
        probe("runtime_import"),
        probe("fixed_input"),
    ] {
        let before = ledger.child_stats();
        let result = shell
            .execute(json!({
                "command":format!("argv {command}"), "cwd":"試験","timeout_ms":9000
            }))
            .await;
        shell.drain_shell_jobs("").await.unwrap();
        let after = ledger.child_stats();
        assert_eq!(after.unconfirmed, 0);
        assert_eq!(
            after.registered - before.registered,
            after.reaped - before.reaped
        );
        match result {
            Ok(output) => eprintln!(
                "LPAC {command}: {}",
                output.content.chars().take(1700).collect::<String>()
            ),
            Err(error) => eprintln!("LPAC {command} rejected: {error}"),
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

#[test]
#[ignore = "private LPAC control"]
fn system_imports() {
    if restricted().is_none() {
        return;
    }
    for name in [
        "version.dll",
        "ws2_32.dll",
        "bcrypt.dll",
        "advapi32.dll",
        "api-ms-win-core-path-l1-1-0.dll",
        "vcruntime140.dll",
    ] {
        let path = wide(OsStr::new(name));
        // SAFETY: fixed, terminated names searched only in System32.
        // This process exits immediately after recording the results.
        let dll =
            unsafe { LoadLibraryExW(path.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if dll.is_null() {
            eprintln!("{name}: {}", io::Error::last_os_error())
        } else {
            eprintln!("{name}: loaded")
        }
    }
}

type Entry = unsafe extern "C" fn(i32, *mut *mut u16) -> i32;
fn runtime(exe: &Path) -> Entry {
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
        let data = fs::read(exe.with_file_name(name)).unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(data)), hash, "{name}");
    }
    eprintln!("pinned Python resources readable");
    let path = wide(exe.with_file_name("python314.dll").as_os_str());
    // SAFETY: absolute, pinned test DLL and private loader directory.
    // Keep this module loaded until the disposable child exits.
    let dll = unsafe {
        LoadLibraryExW(
            path.as_ptr(),
            null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    assert!(
        !dll.is_null(),
        "python314.dll: {}",
        io::Error::last_os_error()
    );
    // SAFETY: retained module and a static terminated symbol name.
    let main = unsafe { GetProcAddress(dll, c"Py_Main".as_ptr().cast()) }.expect("Py_Main");
    eprintln!("resolved Py_Main");
    // SAFETY: the verified Windows x64 build exports the CPython main ABI.
    unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, Entry>(main) }
}

#[test]
#[ignore = "private LPAC control"]
fn runtime_import() {
    if let Some(exe) = restricted() {
        let _entry = runtime(&exe);
    }
}

#[test]
#[ignore = "private LPAC control"]
fn fixed_input() {
    let Some(exe) = restricted() else { return };
    let entry = runtime(&exe);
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
    assert_eq!(code, 0);
}

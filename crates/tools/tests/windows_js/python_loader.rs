//! Disposable diagnostics for the pinned CI interpreter. Only run the
//! controls after a real failure. They cannot replace a failed assertion.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    io::{self, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE},
    Security::{
        GetTokenInformation, TOKEN_GROUPS, TOKEN_QUERY, TokenCapabilities, TokenIsAppContainer,
        TokenIsLessPrivilegedAppContainer,
    },
    System::{
        ApplicationInstallationAndServicing::{ACTCTXW, CreateActCtxW, ReleaseActCtx},
        JobObjects::IsProcessInJob,
        Threading::{GetCurrentProcess, OpenProcessToken},
        WindowsProgramming::ACTCTX_FLAG_RESOURCE_NAME_VALID,
    },
};

pub(super) async fn diagnose(shell: &Shell, ledger: &SpawnLedger) {
    let command = json!([
        "@python-control",
        "--ignored",
        "--exact",
        "python::loader::activation_contexts",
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
            eprintln!("LPAC activation: {line}");
        }
    }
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

fn verified(exe: &Path) {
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
    eprintln!("control: verified");
}

// Data only. Match the compatibility, execution level and path settings
// of the pinned console interpreter in both scratch controls.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
<trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges>
<requestedExecutionLevel level="asInvoker" uiAccess="false"/>
</requestedPrivileges></security></trustInfo>
<compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1"><application>
<supportedOS Id="{e2011457-1546-43c5-a5fe-008deee3d3f0}"/>
<supportedOS Id="{35138b9a-5d96-4fbd-8e2d-a2440225f93a}"/>
<supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}"/>
<supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
<supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
</application></compatibility>
<application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings>
<longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
</windowsSettings></application>
<!--controls-->
</assembly>"#;
const CONTROLS: &str = r#"<dependency><dependentAssembly>
<assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls"
version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
</dependentAssembly></dependency>"#;

fn inspect(label: &str, source: &Path, resource: bool) {
    let path: Vec<_> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut context = ACTCTXW {
        cbSize: size_of::<ACTCTXW>() as u32,
        lpSource: path.as_ptr(),
        ..Default::default()
    };
    if resource {
        // MAKEINTRESOURCEW(2), the ISOLATIONAWARE_MANIFEST_RESOURCE_ID
        // declared in the DLL resources of the pinned interpreter.
        context.dwFlags = ACTCTX_FLAG_RESOURCE_NAME_VALID;
        context.lpResourceName = std::ptr::without_provenance(2);
    }
    // SAFETY: initialized struct and fixed NUL-terminated source stay
    // live through the call. Never activate a context or execute a DLL.
    let handle = unsafe { CreateActCtxW(&context) };
    let error = if handle == INVALID_HANDLE_VALUE {
        io::Error::last_os_error().raw_os_error().unwrap_or(-1)
    } else {
        // SAFETY: release exactly the reference just returned.
        unsafe { ReleaseActCtx(handle) };
        0
    };
    eprintln!("control: {label} error={error}");
}

#[test]
#[ignore = "private LPAC control"]
fn activation_contexts() {
    let Some(exe) = restricted() else { return };
    verified(&exe);
    let scratch = PathBuf::from(std::env::var_os("EVORCH_SCRATCH").unwrap());
    for (name, value) in [("plain.manifest", ""), ("controls.manifest", CONTROLS)] {
        let path = scratch.join(name);
        let mut out = fs::File::create_new(&path).unwrap();
        out.write_all(MANIFEST.replace("<!--controls-->", value).as_bytes())
            .unwrap();
        drop(out);
        inspect(name, &path, false);
    }
    for name in ["python314.dll", "python3.dll"] {
        inspect(name, &exe.with_file_name(name), true);
    }
}

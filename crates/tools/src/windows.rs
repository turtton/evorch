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

/// Use the OS directory, never a project file or an executable found through
/// PATH. The caller has already applied the shell access gate. The resulting
/// command still goes through Sandbox::wrap and the shared owned-job path.
pub(crate) fn shell_invocation(
    script: String,
    interactive: bool,
) -> Result<(String, Vec<String>), crate::ToolError> {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let failure = || crate::ToolError::SpawnFailed {
        command: "Windows PowerShell".into(),
        detail: "cannot verify the installed Windows PowerShell executable".into(),
    };
    let mut buffer = [0u16; 1024];
    // SAFETY: the output buffer is writable for the supplied number of UTF-16 units.
    let n = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if n == 0 || n >= buffer.len() {
        return Err(failure());
    }
    let base = String::from_utf16(&buffer[..n]).map_err(|_| failure())?;
    let path = Path::new(&base).join(r"WindowsPowerShell\v1.0\powershell.exe");
    windows_security::validate_executable(&path).map_err(|_| failure())?;
    let program = path.to_str().ok_or_else(failure)?.to_owned();
    let mut args = vec!["-NoLogo".into(), "-NoProfile".into()];
    if !interactive {
        args.push("-NonInteractive".into());
    }
    args.extend(["-Command".into(), script]);
    Ok((program, args))
}

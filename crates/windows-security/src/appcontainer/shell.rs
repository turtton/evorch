//! Pin inbox applications independently of PATH, ComSpec and the project.
#[cfg(test)]
pub(super) mod formatter;
pub(super) mod git;
mod helper;
mod invocation;
mod portable;
mod search;
use crate::{executable::system_directory, relative, validate_executable};
pub(in crate::appcontainer) use invocation::Pinned;
pub use invocation::{Invocation, MediaTool, Verifier};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

pub(super) struct Image {
    path: PathBuf,
    _pins: Vec<File>,
}
impl Image {
    pub fn installed() -> io::Result<Self> {
        Self::system("cmd.exe")
    }

    #[cfg(test)]
    pub(super) fn qualification_curl() -> io::Result<Self> {
        Self::system("curl.exe")
    }

    fn system(name: &'static str) -> io::Result<Self> {
        let path = system_directory()?.join(name);
        let mut pins = relative::pin_parents(&path)?;
        let exe = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        pins.push(exe);
        validate_executable(&path)?;
        Ok(Self { path, _pins: pins })
    }
    pub fn arguments(&self, args: &[OsString]) -> io::Result<Vec<u16>> {
        crate::startup::command_line(self.path.as_os_str(), args.iter().map(OsString::as_os_str))
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    // /D suppresses registry AutoRun. /S /C strips exactly the outer pair
    // of quotes. The remaining string is command syntax, not a CRT argument.
    pub fn command_line(&self, script: &OsStr) -> io::Result<Vec<u16>> {
        if script.is_empty() || script.encode_wide().any(|c| matches!(c, 0 | 10 | 13)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut line = OsString::from("\"");
        line.push(&self.path);
        line.push("\" /D /Q /E:ON /V:OFF /S /C \"");
        line.push(script);
        line.push("\"");
        let line: Vec<_> = line.encode_wide().chain([0]).collect();
        if line.len() > 8191 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(line)
    }
}

#[test]
fn keeps_command_quotes_and_refuses_truncation() {
    let cmd = Image {
        path: r"C:\Windows\system32\cmd.exe".into(),
        _pins: Vec::new(),
    };
    let script = r#""a b.exe" "作業!" && echo "c:\""#;
    let line = cmd.command_line(OsStr::new(script)).unwrap();
    assert_eq!(
        String::from_utf16(&line).unwrap(),
        format!(
            "\"{}\" /D /Q /E:ON /V:OFF /S /C \"{script}\"\0",
            cmd.path.display()
        )
    );
    for bad in ["", "a\0b", "echo a\necho b", "a\rb", &"🦀".repeat(4096)] {
        assert!(cmd.command_line(OsStr::new(bad)).is_err());
    }
}

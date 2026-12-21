//! Directory aliases for the CLI evaluation boundary. A junction on NTFS
//! exercises a reparse point without requiring symlink privileges.
use std::path::Path;

pub fn create(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let shell = Path::new(&std::env::var_os("SystemRoot").unwrap())
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let result = std::process::Command::new(shell)
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .arg("New-Item -ItemType Junction -Path $env:TEST_LINK -Target $env:TEST_TARGET -ErrorAction Stop | Out-Null")
            .env("TEST_LINK", link)
            .env("TEST_TARGET", target)
            .output().unwrap();
        assert!(result.status.success(), "{result:?}");
    }
    assert_eq!(link.canonicalize().unwrap(), target.canonicalize().unwrap());
}

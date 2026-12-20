//! The read-only system regions of this platform (ADR 0052).
//!
//! The shell's backend and the file-tool check both take them from
//! [`super::SandboxBoundary::new`], so the two see the same system paths.
//!
//! Linux keeps the literal bubblewrap binds. macOS uses narrow subtrees,
//! resolved once per process to their real paths (`/etc` is `/private/etc`);
//! a path missing on this machine is left out. The Homebrew prefix joins them
//! when the macOS backend is enabled (ADR 0052, step 8).

use std::path::PathBuf;

/// The Linux system binds, also used on platforms without a backend.
#[cfg(not(target_os = "macos"))]
const DEFAULT_RO_BINDS: [&str; 6] = ["/usr", "/bin", "/lib", "/lib64", "/etc", "/nix"];

/// The macOS system subtrees before resolution. Not `/System/Volumes/Data` or
/// any other volume path: the Cryptex links resolve below
/// `/System/Volumes/Preboot/Cryptexes`, and only those two are granted.
#[cfg(target_os = "macos")]
const MACOS_SYSTEM: [&str; 13] = [
    "/usr/bin",
    "/usr/lib",
    "/usr/libexec",
    "/usr/share",
    "/bin",
    "/sbin",
    "/System/Library",
    "/System/Cryptexes/App",
    "/System/Cryptexes/OS",
    "/private/etc",
    // dyld caches outside the Cryptex on older releases.
    "/private/var/db/dyld",
    // The timezone database `/usr/share/zoneinfo` links into.
    "/private/var/db/timezone",
    "/nix/store",
];

/// The system regions of this platform, in mount order.
pub(crate) fn platform_system_regions() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        static RESOLVED: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
        RESOLVED
            .get_or_init(|| {
                let selected = developer_dir(
                    std::env::var_os("DEVELOPER_DIR"),
                    std::fs::read_link("/var/db/xcode_select_link").ok(),
                );
                resolve(MACOS_SYSTEM.iter().map(PathBuf::from).chain(selected))
            })
            .clone()
    }
    #[cfg(not(target_os = "macos"))]
    {
        DEFAULT_RO_BINDS.into_iter().map(PathBuf::from).collect()
    }
}

/// Real paths of `paths` that exist, in order, without duplicates.
#[cfg(target_os = "macos")]
fn resolve(paths: impl Iterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut resolved: Vec<PathBuf> = Vec::new();
    for path in paths.filter_map(|path| path.canonicalize().ok()) {
        if !resolved.contains(&path) {
            resolved.push(path);
        }
    }
    resolved
}

#[cfg(target_os = "macos")]
const COMMAND_LINE_TOOLS: &str = "/Library/Developer/CommandLineTools";

/// The selected developer directory, found without starting `xcode-select`:
/// the first of `DEVELOPER_DIR`, the link `xcode-select -s` writes, and the
/// Command Line Tools whose real path is a developer directory. Any other
/// value is ignored, so the variable cannot add an arbitrary system region.
#[cfg(target_os = "macos")]
fn developer_dir(
    variable: Option<std::ffi::OsString>,
    selected: Option<PathBuf>,
) -> Option<PathBuf> {
    variable
        .map(PathBuf::from)
        .into_iter()
        .chain(selected)
        .chain([PathBuf::from(COMMAND_LINE_TOOLS)])
        .filter(|path| path.is_absolute())
        .filter_map(|path| path.canonicalize().ok())
        .find(|path| {
            path.as_path() == std::path::Path::new(COMMAND_LINE_TOOLS)
                || (path.ends_with("Contents/Developer") && path.is_dir())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PathAccess, SandboxBoundary};
    use std::path::Path;

    // Given: the platform's system regions / When: a boundary is built / Then: they are its system
    // paths, and the file-tool check grants read-only access below them and nothing outside.
    #[test]
    fn the_boundary_and_file_tools_use_the_platform_system_regions() {
        let boundary = SandboxBoundary::new(PathBuf::from("/evorch-missing-project"));
        assert_eq!(boundary.system, platform_system_regions());
        let shell = Path::new("/bin/sh").canonicalize().unwrap();
        assert_eq!(boundary.access(&shell), Some(PathAccess::ReadOnly));
    }

    // The Linux contract: the literal binds, unresolved, as bubblewrap mounts them.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_keeps_the_literal_bubblewrap_binds() {
        let expected: Vec<PathBuf> = ["/usr", "/bin", "/lib", "/lib64", "/etc", "/nix"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        assert_eq!(platform_system_regions(), expected);
    }

    // The macOS contract table, written here rather than read from the code under test: what must
    // be readable, and what must stay outside every system region.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_system_regions_follow_the_contract_table() {
        let boundary = SandboxBoundary::new(PathBuf::from("/evorch-missing-project"));
        let readable = [
            "/usr/bin/true",
            "/usr/lib/libSystem.B.dylib",
            "/usr/libexec",
            "/usr/share/zoneinfo/UTC",
            "/bin/sh",
            "/sbin/mount",
            "/System/Library/CoreServices/SystemVersion.plist",
            "/etc/hosts",
        ];
        for path in readable {
            let Ok(real) = Path::new(path).canonicalize() else {
                continue;
            };
            assert_eq!(boundary.access(&real), Some(PathAccess::ReadOnly), "{path}");
        }
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        let tmpdir = std::env::temp_dir().canonicalize().unwrap();
        let outside = [
            PathBuf::from("/System/Volumes/Data/private/etc/hosts"),
            PathBuf::from("/System/Volumes/Data/Users"),
            PathBuf::from("/System/Volumes/Preboot/evorch-other"),
            PathBuf::from("/Users"),
            PathBuf::from("/Library/Keychains"),
            PathBuf::from("/Applications"),
            PathBuf::from("/private/tmp/evorch"),
            PathBuf::from("/private/var/db/evorch"),
            PathBuf::from("/usr/local/evorch"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/nix/var/nix/daemon-socket/socket"),
            home.join("evorch"),
            tmpdir.join("evorch"),
        ];
        for path in outside {
            assert_eq!(boundary.access(&path), None, "{}", path.display());
        }
        for region in &boundary.system {
            assert!(
                region.is_absolute() && region.exists(),
                "{}",
                region.display()
            );
            assert_eq!(&region.canonicalize().unwrap(), region, "not a real path");
        }
    }

    // Given: candidate developer directories, some of them not developer directories at all /
    // When: choosing one / Then: the first whose real path is an app's Contents/Developer wins, and
    // a home directory, a relative path or a link from a Developer name to elsewhere is ignored.
    #[cfg(target_os = "macos")]
    #[test]
    fn developer_dir_accepts_only_a_developer_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let xcode = root.join("Xcode.app/Contents/Developer");
        let beta = root.join("Xcode-beta.app/Contents/Developer");
        let home = root.join("home");
        let disguised = root.join("Fake.app/Contents/Developer");
        for dir in [&xcode, &beta, &home] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::create_dir_all(disguised.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&home, &disguised).unwrap();
        let tools = Path::new(COMMAND_LINE_TOOLS).canonicalize().ok();
        let os = |path: &Path| Some(path.as_os_str().to_owned());
        for (variable, selected, expected) in [
            (os(&beta), Some(xcode.clone()), Some(beta.clone())),
            (os(&home), Some(xcode.clone()), Some(xcode.clone())),
            (os(Path::new("/")), Some(xcode.clone()), Some(xcode.clone())),
            (
                os(Path::new("relative")),
                Some(xcode.clone()),
                Some(xcode.clone()),
            ),
            (os(&disguised), Some(home.clone()), tools.clone()),
            (None, None, tools.clone()),
        ] {
            assert_eq!(developer_dir(variable, selected), expected);
        }
    }
}

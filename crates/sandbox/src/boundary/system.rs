//! The read-only system regions of this platform (ADR 0052).
//!
//! The shell's backend and the file-tool check both take them from
//! [`super::SandboxBoundary::new`], so the two see the same system paths.
//!
//! Linux keeps the literal bubblewrap binds. macOS uses narrow subtrees,
//! resolved once per process to their real paths (`/etc` is `/private/etc`);
//! a path missing on this machine is left out. The Homebrew prefix joins them
//! read-only, with its `var/` excluded (ADR 0052, owner decision 3), unless
//! the configuration opts out before the first boundary is built.

#[cfg(target_os = "macos")]
use std::path::Path;
use std::path::PathBuf;

/// The Linux system binds, also used on platforms without a backend.
#[cfg(not(target_os = "macos"))]
const DEFAULT_RO_BINDS: [&str; 6] = ["/usr", "/bin", "/lib", "/lib64", "/etc", "/nix"];

/// Whether the system regions are real paths resolved once per process. Such a
/// root is used verbatim and never resolved again; it covers nothing once it no
/// longer resolves to itself, so a link put in its place redirects nothing.
pub(crate) const SYSTEM_ROOTS_ARE_FIXED: bool = cfg!(target_os = "macos");

/// The macOS system subtrees and the real path each must resolve to. An entry
/// that resolves anywhere else is left out. Not `/System/Volumes/Data` or any
/// other volume path: only the two Cryptexes resolve below
/// `/System/Volumes/Preboot/Cryptexes`.
#[cfg(target_os = "macos")]
const MACOS_SYSTEM: [(&str, &str); 13] = [
    ("/usr/bin", "/usr/bin"),
    ("/usr/lib", "/usr/lib"),
    ("/usr/libexec", "/usr/libexec"),
    ("/usr/share", "/usr/share"),
    ("/bin", "/bin"),
    ("/sbin", "/sbin"),
    ("/System/Library", "/System/Library"),
    (
        "/System/Cryptexes/App",
        "/System/Volumes/Preboot/Cryptexes/App",
    ),
    (
        "/System/Cryptexes/OS",
        "/System/Volumes/Preboot/Cryptexes/OS",
    ),
    ("/private/etc", "/private/etc"),
    // dyld caches outside the Cryptex on older releases.
    ("/private/var/db/dyld", "/private/var/db/dyld"),
    // The timezone database `/usr/share/zoneinfo` links into.
    ("/private/var/db/timezone", "/private/var/db/timezone"),
    ("/nix/store", "/nix/store"),
];

/// The system regions of this platform, in mount order.
pub(crate) fn platform_system_regions() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        resolved().system.clone()
    }
    #[cfg(not(target_os = "macos"))]
    {
        DEFAULT_RO_BINDS.into_iter().map(PathBuf::from).collect()
    }
}

/// The paths below the system regions that grant nothing, placed right after
/// them in the mount order: the Homebrew prefix's `var/` on macOS.
pub(crate) fn platform_excluded_regions() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        resolved().excluded.clone()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Whether the Homebrew prefix is a system region: `true` unless the
/// configuration opted out with `sandbox.macos.homebrew = false`.
#[cfg(target_os = "macos")]
static HOMEBREW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Sets whether the Homebrew prefix is a system region on macOS, before the
/// first boundary of the process is built. Returns `false`, and changes
/// nothing, when the regions were already chosen otherwise; elsewhere it has
/// no effect and returns `true`.
pub fn set_homebrew_regions(enabled: bool) -> bool {
    #[cfg(target_os = "macos")]
    {
        *HOMEBREW.get_or_init(|| enabled) == enabled
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = enabled;
        true
    }
}

#[cfg(target_os = "macos")]
struct PlatformRegions {
    system: Vec<PathBuf>,
    excluded: Vec<PathBuf>,
}

#[cfg(target_os = "macos")]
fn resolved() -> &'static PlatformRegions {
    static RESOLVED: std::sync::OnceLock<PlatformRegions> = std::sync::OnceLock::new();
    RESOLVED.get_or_init(|| {
        let real = |path: &Path| path.canonicalize().ok();
        let mut system = fixed_regions(&MACOS_SYSTEM, real);
        let selected = developer_dir(
            std::env::var_os("DEVELOPER_DIR"),
            std::fs::read_link("/var/db/xcode_select_link").ok(),
            real,
        );
        system.extend(
            selected
                .map(developer_region)
                .filter(|dir| !system.contains(dir)),
        );
        let mut excluded = Vec::new();
        if *HOMEBREW.get_or_init(|| true)
            && let Some((prefix, data)) = homebrew(Path::new(HOMEBREW_PREFIX), real)
        {
            system.push(prefix);
            excluded.push(data);
        }
        PlatformRegions { system, excluded }
    })
}

/// Where Homebrew installs on this architecture.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const HOMEBREW_PREFIX: &str = "/opt/homebrew";
#[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
const HOMEBREW_PREFIX: &str = "/usr/local";

/// The Homebrew prefix and its `var/` (the data of Homebrew services), when
/// `prefix` is a real directory holding `bin/brew`. Without Homebrew nothing
/// is granted, so an Intel `/usr/local` filled by other installers stays out.
#[cfg(target_os = "macos")]
fn homebrew(prefix: &Path, real: impl Fn(&Path) -> Option<PathBuf>) -> Option<(PathBuf, PathBuf)> {
    if real(prefix).as_deref() != Some(prefix) || !prefix.join("bin/brew").exists() {
        return None;
    }
    Some((prefix.to_owned(), prefix.join("var")))
}

/// The expected real paths of `entries` whose path resolves exactly there, in order.
#[cfg(target_os = "macos")]
fn fixed_regions(
    entries: &[(&str, &str)],
    real: impl Fn(&Path) -> Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut regions: Vec<PathBuf> = Vec::new();
    for (path, expected) in entries {
        let expected = PathBuf::from(expected);
        if real(Path::new(path)).as_ref() == Some(&expected) && !regions.contains(&expected) {
            regions.push(expected);
        }
    }
    regions
}

#[cfg(target_os = "macos")]
const COMMAND_LINE_TOOLS: &str = "/Library/Developer/CommandLineTools";

/// The selected developer directory, found without starting `xcode-select`:
/// the first of `DEVELOPER_DIR`, the link `xcode-select -s` writes, and the
/// Command Line Tools whose real path is an existing developer directory. Any other
/// value is ignored, so the variable cannot add an arbitrary system region.
#[cfg(target_os = "macos")]
fn developer_dir(
    variable: Option<std::ffi::OsString>,
    selected: Option<PathBuf>,
    real: impl Fn(&Path) -> Option<PathBuf>,
) -> Option<PathBuf> {
    variable
        .map(PathBuf::from)
        .into_iter()
        .chain(selected)
        .chain([PathBuf::from(COMMAND_LINE_TOOLS)])
        .filter(|path| path.is_absolute())
        .filter_map(|path| real(&path))
        .find(|path| is_developer_dir(path) && path.is_dir())
}

/// The region a developer directory needs. `xcrun` and `xcodebuild` of an
/// Xcode bundle also read its `Contents/Info.plist` and the frameworks next to
/// `Contents/Developer`, so a bundle's whole `Contents` is the region.
#[cfg(target_os = "macos")]
fn developer_region(dir: PathBuf) -> PathBuf {
    if dir == Path::new(COMMAND_LINE_TOOLS) {
        return dir;
    }
    dir.parent().map_or(dir.clone(), Path::to_path_buf)
}

/// Whether the real path `path` is the Command Line Tools or the
/// `Contents/Developer` of an application bundle. A path below
/// `/System/Volumes` (a Data-volume alias of an application) never is.
#[cfg(target_os = "macos")]
fn is_developer_dir(path: &Path) -> bool {
    if path.starts_with("/System/Volumes") {
        return false;
    }
    let in_bundle = path.ends_with("Contents/Developer")
        && path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::extension)
            .is_some_and(|extension| extension == "app");
    path == Path::new(COMMAND_LINE_TOOLS) || in_bundle
}

#[cfg(all(test, unix))]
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
            PathBuf::from("/nix/var/nix/daemon-socket/socket"),
            home.join("evorch"),
            tmpdir.join("evorch"),
        ];
        for path in outside {
            assert_eq!(boundary.access(&path), None, "{}", path.display());
        }
        // The Homebrew prefix is read-only where Homebrew is installed, and outside otherwise; its
        // `var/` is outside either way.
        let prefix = Path::new(HOMEBREW_PREFIX);
        let homebrew = prefix.join("bin/brew").exists();
        assert_eq!(
            boundary.access(&prefix.join("bin/evorch")),
            homebrew.then_some(PathAccess::ReadOnly)
        );
        assert_eq!(boundary.access(&prefix.join("var/evorch")), None);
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
            let real = |path: &Path| path.canonicalize().ok();
            assert_eq!(developer_dir(variable, selected, real), expected);
        }
    }

    // Given: a directory holding `bin/brew`, one without it, and a link to the first / When: each
    // is checked as the Homebrew prefix / Then: only the real directory with Homebrew counts, and
    // its `var/` is the excluded region.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_real_prefix_with_homebrew_is_a_region() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let brew = root.join("brew");
        let bare = root.join("bare");
        std::fs::create_dir_all(brew.join("bin")).unwrap();
        std::fs::write(brew.join("bin/brew"), "").unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&brew, &link).unwrap();
        let real = |path: &Path| path.canonicalize().ok();
        assert_eq!(
            homebrew(&brew, real),
            Some((brew.clone(), brew.join("var")))
        );
        assert_eq!(homebrew(&bare, real), None);
        assert_eq!(homebrew(&link, real), None);
    }

    // Given: an Xcode bundle's developer directory and the Command Line Tools / When: choosing
    // the region each needs / Then: the bundle's whole Contents, and the Command Line Tools as is.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_xcode_bundle_reads_its_whole_contents() {
        assert_eq!(
            developer_region(PathBuf::from("/Applications/Xcode.app/Contents/Developer")),
            PathBuf::from("/Applications/Xcode.app/Contents")
        );
        assert_eq!(
            developer_region(PathBuf::from(COMMAND_LINE_TOOLS)),
            PathBuf::from(COMMAND_LINE_TOOLS)
        );
    }

    // Given: developer directories that are Data-volume aliases of an application, or volume
    // paths with the Contents/Developer suffix / When: checked / Then: none is accepted, while the
    // same application at its own path and the Command Line Tools are.
    #[cfg(target_os = "macos")]
    #[test]
    fn data_volume_aliases_are_not_developer_directories() {
        for path in [
            "/System/Volumes/Data/Applications/Xcode.app/Contents/Developer",
            "/System/Volumes/Data/Library/Developer/CommandLineTools",
            "/System/Volumes/Preboot/Xcode.app/Contents/Developer",
            "/Users/someone/Contents/Developer",
            "/Applications/Xcode/Contents/Developer",
            "/",
        ] {
            assert!(!is_developer_dir(Path::new(path)), "{path}");
        }
        for path in [
            "/Applications/Xcode.app/Contents/Developer",
            "/Applications/Xcode-beta.app/Contents/Developer",
            COMMAND_LINE_TOOLS,
        ] {
            assert!(is_developer_dir(Path::new(path)), "{path}");
        }
        let aliased = |path: &Path| {
            Some(Path::new("/System/Volumes/Data").join(path.strip_prefix("/").unwrap()))
        };
        let variable = Some("/Applications/Xcode.app/Contents/Developer".into());
        assert_eq!(developer_dir(variable, None, aliased), None);
    }

    // Given: fixed system entries whose real path is elsewhere than expected (a Data-volume alias,
    // HOME, or another Cryptex) / When: the regions are resolved / Then: only the entries that
    // resolve to their expected destination are kept.
    #[cfg(target_os = "macos")]
    #[test]
    fn fixed_system_entries_must_resolve_to_their_expected_destination() {
        let real = |path: &Path| {
            Some(PathBuf::from(match path.to_str().unwrap() {
                "/usr/bin" => "/usr/bin",
                "/usr/lib" => "/System/Volumes/Data/usr/lib",
                "/private/etc" => "/Users/someone",
                "/System/Cryptexes/App" => "/System/Volumes/Preboot/Cryptexes/App",
                "/System/Cryptexes/OS" => "/System/Volumes/Preboot/Cryptexes/App",
                _ => return None,
            }))
        };
        assert_eq!(
            fixed_regions(&MACOS_SYSTEM, real),
            [
                PathBuf::from("/usr/bin"),
                PathBuf::from("/System/Volumes/Preboot/Cryptexes/App"),
            ]
        );
    }

    // Given: DEVELOPER_DIR naming a regular file at an app's Contents/Developer, and a valid
    // selection after it / When: choosing / Then: the file is skipped and the selection wins.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_named_like_a_developer_directory_does_not_shadow_the_next_candidate() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let file = root.join("File.app/Contents/Developer");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        let xcode = root.join("Xcode.app/Contents/Developer");
        std::fs::create_dir_all(&xcode).unwrap();
        let real = |path: &Path| path.canonicalize().ok();
        let variable = Some(file.into_os_string());
        assert_eq!(
            developer_dir(variable, Some(xcode.clone()), real),
            Some(xcode)
        );
    }
}

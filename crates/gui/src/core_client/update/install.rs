//! How this build was installed.
//!
//! A Nix build is recognised by where the running executable lives, not by any record: the
//! canonical path of the executable is inside the Nix store. Nothing else is inferred (the
//! store's `manifest` and profiles are not read).
use std::path::{Path, PathBuf};

const STORE: &str = "/nix/store";

/// What the running build was installed with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Installation {
    Nix,
    Unknown,
}

/// `exe` must already be canonical: a symlink such as `~/.nix-profile/bin/evorch-gui` says
/// nothing about where the build is.
pub fn guess(exe: &Path) -> Installation {
    if exe.starts_with(STORE) {
        Installation::Nix
    } else {
        Installation::Unknown
    }
}

/// The canonical path of the running executable, `None` if it cannot be resolved.
pub fn own_exe() -> Option<PathBuf> {
    std::fs::canonicalize(std::env::current_exe().ok()?).ok()
}

pub fn current() -> Installation {
    static CURRENT: std::sync::OnceLock<Installation> = std::sync::OnceLock::new();
    *CURRENT.get_or_init(|| own_exe().map_or(Installation::Unknown, |exe| guess(&exe)))
}

/// The places a `nix` is usually found, most specific first: NixOS, the multi-user default
/// profile, the single-user profile, the profile of recent `nix profile` and the one a
/// distribution package puts in `/usr/bin`.
pub fn nix_locations(home: Option<&Path>) -> Vec<PathBuf> {
    let mut locations = vec![
        PathBuf::from("/run/current-system/sw/bin/nix"),
        PathBuf::from("/nix/var/nix/profiles/default/bin/nix"),
    ];
    if let Some(home) = home {
        locations.push(home.join(".nix-profile/bin/nix"));
        locations.push(home.join(".local/state/nix/profile/bin/nix"));
    }
    locations.push(PathBuf::from("/usr/bin/nix"));
    locations
}

/// The `nix` executables that exist, in [`nix_locations`] order.
pub fn nix_candidates(home: Option<&Path>, is_executable: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    nix_locations(home)
        .into_iter()
        .filter(|path| is_executable(path))
        .collect()
}

/// [`nix_candidates`] on this machine.
#[cfg(unix)]
pub fn installed_nix() -> Vec<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    nix_candidates(home.as_deref().filter(|home| home.is_absolute()), |path| {
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_path_is_nix_and_anything_else_is_unknown() {
        for (path, expected) in [
            (
                "/nix/store/8k2q4x-evorch-gui-cef-0.12.0/libexec/evorch-gui-cef/evorch-gui",
                Installation::Nix,
            ),
            ("/usr/local/bin/evorch-gui", Installation::Unknown),
            (
                "/home/me/.nix-profile/bin/evorch-gui",
                Installation::Unknown,
            ),
            ("/nix/storefront/evorch-gui", Installation::Unknown),
            ("relative/evorch-gui", Installation::Unknown),
        ] {
            assert_eq!(guess(Path::new(path)), expected, "{path}");
        }
    }

    #[test]
    fn a_nix_in_usr_bin_alone_is_found() {
        let found = nix_candidates(None, |path| path == Path::new("/usr/bin/nix"));
        assert_eq!(found, [PathBuf::from("/usr/bin/nix")]);
    }

    #[test]
    fn the_first_nix_found_comes_first_and_missing_ones_are_left_out() {
        let home = Path::new("/home/me");
        let found = nix_candidates(Some(home), |path| {
            path.ends_with("profiles/default/bin/nix") || path.starts_with(home)
        });
        assert_eq!(
            found,
            [
                PathBuf::from("/nix/var/nix/profiles/default/bin/nix"),
                PathBuf::from("/home/me/.nix-profile/bin/nix"),
                PathBuf::from("/home/me/.local/state/nix/profile/bin/nix"),
            ]
        );
        assert!(nix_candidates(None, |_| false).is_empty());
        assert_eq!(nix_locations(None).len(), 3);
    }
}

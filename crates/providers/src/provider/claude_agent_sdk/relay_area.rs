//! The short directory of one sign-in's relay sockets.
//!
//! A unix socket path is at most 107 bytes, and a sign-in's staging area is below the config
//! directory, which can be long, so the two relays' sockets (`l.sock` of the login, `p.sock` of
//! the check) cannot be made there. They are made in a directory of their own, directly below a
//! base that is judged first and by the same rules as the credential store's ancestors
//! ([`super::auth_store`]): the base is entered without following a link, and every directory
//! above it belongs to this user or root and is one nobody else can rename entries in (a sticky
//! directory is fine).
//!
//! - `$XDG_RUNTIME_DIR` is taken only when it is UTF-8, absolute, at most 48 bytes, a private
//!   directory of this user, and all of the above holds. Otherwise it is not used.
//! - `/tmp` is taken when it belongs to this user or root and, if others can write in it, is
//!   sticky. On macOS `/tmp` is a link, which the no-follow open refuses, so the shared base is
//!   its literal target `/private/tmp`, judged by the same rules.
//! - When neither is fit the sign-in does not start. There is no other place.
//!
//! The area is made with `mkdirat` from the judged base's descriptor (mode 0700, a name of the
//! host's own that is never reused), and only this area, found again by the identity it had when
//! it was made, is removed when the sign-in ends: its two socket names and then the directory,
//! never a tree. What a crash leaves (a directory holding at most dead socket files, no
//! credential) is not swept at start: nothing that is not this process's own is ever removed
//! from a directory other users can write in.

use std::{
    ffi::{OsStr, OsString},
    os::fd::OwnedFd,
    path::PathBuf,
};

use sandbox::pinned::{self, ChildKind, ChildMeta};

const PREFIX: &str = "evorch-sg-";
/// The longest `$XDG_RUNTIME_DIR` that leaves the socket path well inside the limit.
const XDG_MAX_BYTES: usize = 48;
const SOCKETS: [&str; 2] = ["l.sock", "p.sock"];

/// A place the area could be made, and whether it must be a private directory of this user
/// (the runtime directory) or may be a shared sticky one (`/tmp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Base {
    path: PathBuf,
    private: bool,
}

/// The places to try, in order: the runtime directory when it is usable as a path at all, then
/// `/tmp`. Whether each is safe is judged when it is opened.
pub(super) fn candidates(runtime_dir: Option<OsString>) -> Vec<Base> {
    let mut found = Vec::new();
    if let Some(path) = runtime_dir
        .and_then(|value| value.into_string().ok())
        .map(PathBuf::from)
        && path.is_absolute()
        && path.as_os_str().len() <= XDG_MAX_BYTES
    {
        found.push(Base {
            path,
            private: true,
        });
    }
    found.push(Base {
        path: PathBuf::from(SHARED_BASE),
        private: false,
    });
    found
}

/// The shared base: `/tmp`, or on macOS its literal target, since `/tmp` is a link there.
pub(super) const SHARED_BASE: &str = if cfg!(target_os = "macos") {
    "/private/tmp"
} else {
    "/tmp"
};

/// Whether a base, with the directories above it, can hold the area. Decided on metadata alone.
pub(super) fn fit(base: &ChildMeta, ancestors: &[ChildMeta], uid: u32, private: bool) -> bool {
    let trusted =
        |meta: &ChildMeta| meta.kind == ChildKind::Directory && (meta.uid == uid || meta.uid == 0);
    let replaceable = |meta: &ChildMeta| meta.mode & 0o022 != 0 && meta.mode & 0o1000 == 0;
    if !ancestors
        .iter()
        .all(|ancestor| trusted(ancestor) && !replaceable(ancestor))
    {
        return false;
    }
    if private {
        base.kind == ChildKind::Directory && base.uid == uid && base.mode & 0o077 == 0
    } else {
        trusted(base) && !replaceable(base)
    }
}

/// The relay directory of one sign-in. Dropping it removes it.
pub(super) struct RelayArea {
    base: OwnedFd,
    name: String,
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl RelayArea {
    /// Makes the area below the first fit base of the environment.
    ///
    /// # Errors
    /// No base is fit, or the directory could not be made.
    pub(super) fn make() -> std::io::Result<Self> {
        let uid = rustix::process::getuid().as_raw();
        Self::make_in(&candidates(std::env::var_os("XDG_RUNTIME_DIR")), uid)
    }

    fn make_in(bases: &[Base], uid: u32) -> std::io::Result<Self> {
        for base in bases {
            let Ok(dir) = pinned::open_absolute_directory(&base.path) else {
                continue;
            };
            if !fit(&dir.meta, &dir.ancestors, uid, base.private) {
                continue;
            }
            for _ in 0..4 {
                let name = format!("{PREFIX}{}", random_hex()?);
                match rustix::fs::mkdirat(
                    &dir.fd,
                    name.as_str(),
                    rustix::fs::Mode::from_raw_mode(0o700),
                ) {
                    Ok(()) => {
                        let made = pinned::open_child_directory(&dir.fd, OsStr::new(&name))?;
                        let meta = pinned::stat_fd_meta(&made)?;
                        return Ok(Self {
                            path: base.path.join(&name),
                            base: dir.fd,
                            name,
                            dev: meta.dev,
                            ino: meta.ino,
                        });
                    }
                    Err(rustix::io::Errno::EXIST) => {}
                    Err(error) => return Err(std::io::Error::from(error)),
                }
            }
        }
        Err(std::io::Error::other(
            "no trustworthy short directory for the relay socket",
        ))
    }

    /// The path of the socket `name` (`l.sock`, `p.sock`) in the area.
    pub(super) fn socket(&self, name: &str) -> PathBuf {
        debug_assert!(SOCKETS.contains(&name));
        self.path.join(name)
    }

    #[cfg(test)]
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for RelayArea {
    fn drop(&mut self) {
        let Ok(area) = pinned::open_child_directory(&self.base, OsStr::new(&self.name)) else {
            return;
        };
        let Ok(meta) = pinned::stat_fd_meta(&area) else {
            return;
        };
        if meta.dev != self.dev || meta.ino != self.ino {
            return;
        }
        for socket in SOCKETS {
            let _ = rustix::fs::unlinkat(&area, socket, rustix::fs::AtFlags::empty());
        }
        let _ = rustix::fs::unlinkat(
            &self.base,
            self.name.as_str(),
            rustix::fs::AtFlags::REMOVEDIR,
        );
    }
}

fn random_hex() -> std::io::Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        path::Path,
    };

    use super::*;

    const US: u32 = 1000;

    fn dir(uid: u32, mode: u32) -> ChildMeta {
        ChildMeta {
            kind: ChildKind::Directory,
            mode: 0o040_000 | mode,
            size: 0,
            uid,
            nlink: 2,
            dev: 1,
            ino: 1,
            ctime_sec: 0,
            ctime_nsec: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
        }
    }

    // Given: the metadata of a base and of the directories above it
    // When: the base is judged as a runtime directory (private) or as a shared one
    // Then: a runtime directory must be this user's, with no group or other access, and a shared
    //       one this user's or root's, sticky when others can write; every directory above must be
    //       this user's or root's and not renameable by others unless sticky
    #[test]
    fn a_base_is_fit_only_for_this_user_and_root_and_only_if_nobody_else_can_replace_it() {
        let above = [dir(0, 0o755), dir(US, 0o755)];
        assert!(
            fit(&dir(US, 0o700), &above, US, true),
            "a private runtime directory"
        );
        assert!(
            !fit(&dir(US + 1, 0o700), &above, US, true),
            "another user's"
        );
        assert!(
            !fit(&dir(0, 0o700), &above, US, true),
            "root's is not this user's runtime directory"
        );
        assert!(!fit(&dir(US, 0o750), &above, US, true), "group can read");
        assert!(!fit(&dir(US, 0o770), &above, US, true), "group can write");
        assert!(!fit(&dir(US, 0o707), &above, US, true), "others can write");

        let tmp = [dir(0, 0o755)];
        assert!(fit(&dir(0, 0o1777), &tmp, US, false), "root's sticky /tmp");
        assert!(
            !fit(&dir(0, 0o777), &tmp, US, false),
            "root's /tmp without the sticky bit"
        );
        assert!(
            fit(&dir(US, 0o755), &tmp, US, false),
            "this user's, others cannot write"
        );
        assert!(
            !fit(&dir(US + 1, 0o1777), &tmp, US, false),
            "another user's, even if sticky"
        );

        for (ancestor, fine) in [
            (dir(0, 0o755), true),
            (dir(0, 0o1777), true),
            (dir(US, 0o700), true),
            (dir(US + 1, 0o755), false),
            (dir(0, 0o777), false),
            (dir(US, 0o775), false),
            (dir(US, 0o757), false),
        ] {
            assert_eq!(
                fit(&dir(US, 0o700), &[ancestor], US, true),
                fine,
                "an ancestor {:o} of {}",
                ancestor.mode & 0o7777,
                ancestor.uid
            );
        }
        let mut file = dir(0, 0o755);
        file.kind = ChildKind::File;
        assert!(
            !fit(&dir(US, 0o700), &[file], US, true),
            "an ancestor that is not a directory"
        );
    }

    // Given: values of $XDG_RUNTIME_DIR
    // When: the candidates are listed
    // Then: only an absolute, UTF-8 value of at most 48 bytes is a candidate, before /tmp, and
    //       /tmp is always the last
    #[test]
    fn a_runtime_dir_that_is_not_a_short_absolute_utf8_path_is_not_a_candidate() {
        use std::os::unix::ffi::OsStringExt;
        let tmp = Base {
            path: PathBuf::from(SHARED_BASE),
            private: false,
        };
        let usable = candidates(Some(OsString::from("/run/user/1000")));
        assert_eq!(
            usable,
            [
                Base {
                    path: PathBuf::from("/run/user/1000"),
                    private: true
                },
                tmp.clone()
            ]
        );
        for refused in [
            OsString::from("run/user/1000"),
            OsString::from(""),
            OsString::from(format!("/{}", "x".repeat(48))),
            OsString::from_vec(b"/run/user/\xff".to_vec()),
        ] {
            assert_eq!(
                candidates(Some(refused.clone())),
                std::slice::from_ref(&tmp),
                "{refused:?}"
            );
        }
        assert_eq!(candidates(None), [tmp]);
        assert_eq!(
            candidates(Some(OsString::from(format!("/{}", "x".repeat(47))))).len(),
            2,
            "48 bytes still fit"
        );
    }

    fn scratch() -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix("ra")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn uid() -> u32 {
        rustix::process::getuid().as_raw()
    }

    fn runtime(path: &Path) -> Base {
        Base {
            path: path.to_path_buf(),
            private: true,
        }
    }

    fn shared(path: &Path) -> Base {
        Base {
            path: path.to_path_buf(),
            private: false,
        }
    }

    // Given: a private runtime directory of this user
    // When: an area is made
    // Then: it is in that directory, private, this user's, with a name of the host's own shape,
    //       and two areas never share a name
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn an_area_is_made_private_below_a_private_runtime_directory() {
        let base = scratch();
        let first = RelayArea::make_in(&[runtime(base.path())], uid()).unwrap();
        let second = RelayArea::make_in(&[runtime(base.path())], uid()).unwrap();
        assert_ne!(first.path(), second.path());
        for area in [&first, &second] {
            assert_eq!(area.path().parent(), Some(base.path()));
            let name = area.path().file_name().unwrap().to_str().unwrap();
            assert!(name.strip_prefix(PREFIX).is_some_and(
                |rest| rest.len() == 16 && rest.bytes().all(|b| b.is_ascii_hexdigit())
            ));
            let meta = std::fs::metadata(area.path()).unwrap();
            assert_eq!(std::os::unix::fs::MetadataExt::uid(&meta), uid());
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        }
    }

    // Given: runtime directories that are not fit (others can write, group can read, a link, a
    //        link on the way, an ancestor others can rename in) and a fit directory after them
    // When: an area is made
    // Then: nothing is made in an unfit one, nothing behind a link, and the fit one is used
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn an_unfit_runtime_directory_is_skipped_and_the_next_base_is_used() {
        let fit_base = scratch();
        let root = scratch();
        let mk = |name: &str, mode: u32| {
            let path = root.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let writable = mk("writable", 0o777);
        let readable = mk("readable", 0o750);
        let real = mk("real", 0o700);
        let link = root.path().join("link");
        symlink(&real, &link).unwrap();
        let below_link = link.join("inner");
        std::fs::create_dir(real.join("inner")).unwrap();
        std::fs::set_permissions(real.join("inner"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let loose = mk("loose", 0o777);
        let under_loose = loose.join("child");
        std::fs::create_dir(&under_loose).unwrap();
        std::fs::set_permissions(&under_loose, std::fs::Permissions::from_mode(0o700)).unwrap();

        let unfit = [
            writable.clone(),
            readable.clone(),
            link.clone(),
            below_link,
            under_loose.clone(),
        ];
        let bases: Vec<Base> = unfit
            .iter()
            .map(|path| runtime(path))
            .chain([runtime(fit_base.path())])
            .collect();
        let area = RelayArea::make_in(&bases, uid()).unwrap();
        assert_eq!(area.path().parent(), Some(fit_base.path()));
        for path in unfit.iter().chain([&real]) {
            let made: Vec<_> = std::fs::read_dir(path)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(PREFIX))
                .collect();
            assert!(made.is_empty(), "{} holds an area", path.display());
        }
    }

    // Given: no base that is fit
    // When: an area is made
    // Then: it fails without making anything, so a sign-in stops before any process
    #[test]
    fn with_no_fit_base_there_is_no_area() {
        let root = scratch();
        let loose = root.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(RelayArea::make_in(&[runtime(&loose), shared(&loose)], uid()).is_err());
        assert!(RelayArea::make_in(&[], uid()).is_err());
        assert_eq!(std::fs::read_dir(&loose).unwrap().count(), 0);
    }

    // Given: a shared base next to areas and files that are not this one's
    // When: this area is dropped, with its sockets in it
    // Then: only its own directory goes; a neighbour of the same prefix, its content and an
    //       unrelated file stay, and an area that was replaced by another directory is not removed
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn dropping_removes_only_its_own_area() {
        let base = scratch();
        let neighbour = base.path().join(format!("{PREFIX}0123456789abcdef"));
        std::fs::create_dir(&neighbour).unwrap();
        std::fs::write(neighbour.join("keep"), b"x").unwrap();
        std::fs::write(base.path().join("other-file"), b"x").unwrap();
        let area = RelayArea::make_in(&[shared(base.path())], uid()).unwrap();
        let own = area.path().to_path_buf();
        std::fs::write(area.socket("l.sock"), b"").unwrap();
        std::fs::write(area.socket("p.sock"), b"").unwrap();
        drop(area);
        assert!(!own.exists());
        assert!(neighbour.join("keep").exists());
        assert!(base.path().join("other-file").exists());

        let area = RelayArea::make_in(&[shared(base.path())], uid()).unwrap();
        let own = area.path().to_path_buf();
        std::fs::remove_dir(&own).unwrap();
        std::fs::create_dir(&own).unwrap();
        std::fs::write(own.join("not-ours"), b"x").unwrap();
        drop(area);
        assert!(
            own.join("not-ours").exists(),
            "a directory that is not the one made is left"
        );
    }

    // Given: relay areas of the same name shape that this process did not make, in the real /tmp
    //        and in a runtime directory, and the managed root of a config directory
    // When: the startup cleanup runs
    // Then: it removes nothing that is not in the managed root: no relay area is touched, whatever
    //       its name, owner or process
    #[test]
    fn the_startup_cleanup_never_touches_a_relay_area() {
        let runtime = scratch();
        let root = scratch();
        let managed = root.path().join("claude-agent-sdk");
        std::fs::create_dir(&managed).unwrap();
        let unique = random_hex().unwrap();
        let in_tmp = PathBuf::from("/tmp").join(format!("{PREFIX}{unique}"));
        let in_runtime = runtime.path().join(format!("{PREFIX}0123456789abcdef"));
        let dead_process = runtime.path().join(format!("{PREFIX}999999999-01234567"));
        for area in [&in_tmp, &in_runtime, &dead_process] {
            std::fs::create_dir(area).unwrap();
            std::fs::write(area.join("l.sock"), b"x").unwrap();
        }
        super::super::managed::clean_leftovers(&managed);
        super::super::managed::clean_leftovers(runtime.path());
        for area in [&in_tmp, &in_runtime, &dead_process] {
            assert!(
                area.join("l.sock").exists(),
                "{} was touched",
                area.display()
            );
        }
        std::fs::remove_dir_all(&in_tmp).unwrap();
    }

    // Given: a macOS host with no usable $XDG_RUNTIME_DIR, where /tmp is a link
    // When: an area is made from the candidates of that environment
    // Then: it is made below the literal /private/tmp, private to this user, and removed on drop
    #[cfg(target_os = "macos")]
    #[test]
    fn with_no_runtime_dir_a_mac_makes_the_area_below_private_tmp() {
        let area = RelayArea::make_in(&candidates(None), uid()).unwrap();
        let path = area.socket("p.sock").parent().unwrap().to_path_buf();
        let meta = std::fs::metadata(&path).unwrap();

        assert!(path.starts_with("/private/tmp"), "{}", path.display());
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777,
            0o700
        );
        drop(area);
        assert!(!path.exists());
    }
}

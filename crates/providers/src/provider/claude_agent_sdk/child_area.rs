//! The child's own directories on macOS (ADR 0053 D3): its working directory, HOME and TMPDIR.
//!
//! The pinned CLI names its working directory in every request and writes its temporary files
//! under paths it shows the model, and it adds a "working directory changed" reminder to the
//! conversation when a relaunch of a session has another one. On Linux these are the mount
//! points `/work` and `/tmp`; macOS has no remapping, so the child gets real paths that carry no
//! host identity (no home directory, no account name):
//!
//! - its working directory is `/private/tmp/evorch-cw-<uid>/work`, one directory for every launch
//!   of this user, so that the start of every session's prompt is the same, as on Linux, and a
//!   new session that replays a run's history keeps the old one's prompt cache. The child may
//!   read it but not write to it (its profile names it read-only), and each launch checks that it
//!   is still an empty private directory and makes it empty again if it is not;
//! - its HOME and TMPDIR are `/private/tmp/evorch-cw-<uid>/<key>/{h,t}`, where the key is a hash
//!   of the run, the session and the launch's role: the same for every launch of one session and
//!   made empty at each one.
//!
//! `evorch-cw-<uid>` is an owner-only area judged like the sign-in's relay area
//! ([`super::relay_area`]): `/private/tmp` is entered without following a link and must belong to
//! this user or root and be sticky where others can write, and the area itself, entered without
//! following a link, must be a directory of this user that nobody else can enter. A name someone
//! else made refuses the launch. Once the launch is confirmed stopped, the session empties its
//! HOME and TMPDIR again ([`ChildArea::clear`]): what the child wrote there (an input image the
//! CLI keeps below TMPDIR, say) does not outlast the launch, and what is left of a finished
//! session is two empty directories inside this user's private area.

use std::{
    ffi::OsStr,
    io,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
};

use sandbox::pinned::{self, ChildKind};
use sha2::{Digest, Sha256};

use super::relay_area::fit;

const AREA_PREFIX: &str = "evorch-cw-";
/// The working directory of every launch, inside the area. No key has this name: keys are hex.
const WORK: &str = "work";

/// The directories of one launch (see the [module documentation](self)).
#[derive(Debug, Clone)]
pub(super) struct ChildArea {
    /// Shared by every launch, read-only for the child, empty.
    pub(super) work: PathBuf,
    /// This session's own, made empty at each launch and after it.
    pub(super) home: PathBuf,
    /// This session's own, made empty at each launch and after it.
    pub(super) tmp: PathBuf,
}

/// The name of a launch's directory: stable for one run, session and role, and telling nothing
/// about the host.
pub(super) fn key(run_id: &str, session_id: &str, role: &str) -> String {
    let mut hash = Sha256::new();
    for part in ["evorch-child-area", run_id, session_id, role] {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    hash.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn private_child(parent: &OwnedFd, name: &str, uid: u32, shown: &Path) -> io::Result<OwnedFd> {
    match rustix::fs::mkdirat(parent, name, rustix::fs::Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(io::Error::from(error)),
    }
    let dir = pinned::open_child_directory(parent, OsStr::new(name))?;
    let meta = pinned::stat_fd_meta(&dir)?;
    if meta.kind != ChildKind::Directory || meta.uid != uid || meta.mode & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "the child's directory area: {} is not a private directory of this user",
            shown.display()
        )));
    }
    Ok(dir)
}

impl ChildArea {
    /// Makes the launch's directories ready below this user's area in `/private/tmp`: the shared
    /// working directory checked (and emptied if it is not), HOME and TMPDIR made again, empty.
    ///
    /// # Errors
    /// The base or the area is not trustworthy, or a directory cannot be made.
    #[cfg(target_os = "macos")]
    pub(super) fn fresh(key: &str) -> io::Result<Self> {
        let uid = rustix::process::getuid().as_raw();
        Self::fresh_in(Path::new(super::relay_area::SHARED_BASE), uid, key)
    }

    fn fresh_in(base: &Path, uid: u32, key: &str) -> io::Result<Self> {
        let dir = pinned::open_absolute_directory(base)?;
        if !fit(&dir.meta, &dir.ancestors, uid, false) {
            return Err(io::Error::other(format!(
                "the child's directory area: {} is not trustworthy",
                base.display()
            )));
        }
        let name = format!("{AREA_PREFIX}{uid}");
        let root = base.join(&name);
        let area = private_child(&dir.fd, &name, uid, &root)?;
        // Only this user can change entries of the area, so its paths stay the ones judged.
        let work = root.join(WORK);
        private_child(&area, WORK, uid, &work)?;
        if std::fs::read_dir(&work)?.next().is_some() {
            tracing::warn!("the Claude Agent SDK child's shared working directory was not empty");
            std::fs::remove_dir_all(&work)?;
            private_child(&area, WORK, uid, &work)?;
        }
        let launch = root.join(key);
        match std::fs::remove_dir_all(&launch) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        rustix::fs::mkdirat(&area, key, rustix::fs::Mode::from_raw_mode(0o700))?;
        let made = pinned::open_child_directory(&area, OsStr::new(key))?;
        for sub in ["h", "t"] {
            rustix::fs::mkdirat(&made, sub, rustix::fs::Mode::from_raw_mode(0o700))?;
        }
        Ok(Self {
            work,
            home: launch.join("h"),
            tmp: launch.join("t"),
        })
    }

    /// Empties the session's HOME and TMPDIR, keeping their names, once the launch is stopped.
    /// The shared working directory is not the session's to empty.
    ///
    /// # Errors
    /// A directory cannot be removed or made again.
    pub(super) fn clear(&self) -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        for dir in [&self.home, &self.tmp] {
            match std::fs::remove_dir_all(dir) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            std::fs::DirBuilder::new().mode(0o700).create(dir)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn uid() -> u32 {
        rustix::process::getuid().as_raw()
    }

    fn base() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    fn assert_empty_and_private(dir: &Path) {
        assert_eq!(
            std::fs::read_dir(dir).unwrap().count(),
            0,
            "{}",
            dir.display()
        );
        let mode = std::fs::metadata(dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{}", dir.display());
    }

    // Given: two launches of one session and one launch of another session or role
    // When: their keys are made
    // Then: the session's launches share one key, the others do not, and no key names its inputs
    #[test]
    fn a_session_keeps_one_key_and_the_key_tells_nothing() {
        let first = key("run-1", "session-1", "session");
        assert_eq!(first, key("run-1", "session-1", "session"));
        assert_ne!(first, key("run-1", "session-1", "check"));
        assert_ne!(first, key("run-1", "session-2", "session"));
        assert_ne!(first, key("run-2", "session-1", "session"));
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(first, WORK);
    }

    // Given: a launch whose HOME and TMPDIR the child wrote into
    // When: the session is launched again
    // Then: the paths are the same, empty again, private, and contain no home path
    #[test]
    fn a_relaunch_gets_the_same_paths_made_empty_again() {
        let (_dir, base) = base();
        let key = key("run", "session", "session");
        let first = ChildArea::fresh_in(&base, uid(), &key).unwrap();
        std::fs::write(first.home.join("left"), b"x").unwrap();
        std::fs::write(first.tmp.join("left"), b"x").unwrap();

        let again = ChildArea::fresh_in(&base, uid(), &key).unwrap();

        assert_eq!(again.work, first.work);
        assert_eq!(again.home, first.home);
        assert_eq!(again.tmp, first.tmp);
        for dir in [&again.work, &again.home, &again.tmp] {
            assert_empty_and_private(dir);
        }
        let name = format!("{AREA_PREFIX}{}", uid());
        assert_eq!(
            again.tmp.strip_prefix(&base).unwrap(),
            Path::new(&name).join(&key).join("t")
        );
        let home = std::env::var("HOME").unwrap();
        assert!(!Path::new(super::super::relay_area::SHARED_BASE).starts_with(&home));
    }

    // Given: launches of two sessions, a check and a sign-in
    // When: their directories are made
    // Then: all of them have the one working directory of the area, and each its own HOME and
    //       TMPDIR
    #[test]
    fn every_launch_has_the_one_working_directory_and_its_own_home_and_tmp() {
        let (_dir, base) = base();
        let areas: Vec<ChildArea> = [
            key("run", "session-1", "session"),
            key("run", "session-2", "session"),
            key("run", "session-1", "check"),
            key("other-run", "session-3", "login"),
        ]
        .iter()
        .map(|key| ChildArea::fresh_in(&base, uid(), key).unwrap())
        .collect();

        let name = format!("{AREA_PREFIX}{}", uid());
        for area in &areas {
            assert_eq!(area.work, base.join(&name).join(WORK));
        }
        let mut own: Vec<&PathBuf> = areas.iter().flat_map(|a| [&a.home, &a.tmp]).collect();
        own.sort();
        own.dedup();
        assert_eq!(own.len(), areas.len() * 2);
    }

    // Given: a shared working directory that is not empty (something wrote into it)
    // When: a launch makes its directories
    // Then: the working directory is empty and private again
    #[test]
    fn a_working_directory_that_is_not_empty_is_made_empty_again() {
        let (_dir, base) = base();
        let first = ChildArea::fresh_in(&base, uid(), &key("run", "a", "session")).unwrap();
        std::fs::create_dir(first.work.join("nested")).unwrap();
        std::fs::write(first.work.join("nested/left"), b"x").unwrap();

        let next = ChildArea::fresh_in(&base, uid(), &key("run", "b", "session")).unwrap();

        assert_eq!(next.work, first.work);
        assert_empty_and_private(&next.work);
    }

    // Given: a shared working directory others can enter, or a link in its place
    // When: a launch makes its directories
    // Then: it is refused and nothing is made through the link
    #[test]
    fn a_working_directory_that_is_not_private_or_is_a_link_is_refused() {
        let (_dir, base) = base();
        let first = ChildArea::fresh_in(&base, uid(), &key("run", "a", "session")).unwrap();
        std::fs::set_permissions(&first.work, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ChildArea::fresh_in(&base, uid(), &key("run", "b", "session")).is_err());

        std::fs::remove_dir(&first.work).unwrap();
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &first.work).unwrap();
        assert!(ChildArea::fresh_in(&base, uid(), &key("run", "b", "session")).is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    // Given: a launch whose child left files and a nested directory in its HOME and TMPDIR
    // When: the stopped launch's directories are cleared
    // Then: the same paths remain, empty and private, and the shared working directory stays
    #[test]
    fn a_cleared_launch_keeps_its_paths_and_nothing_else() {
        let (_dir, base) = base();
        let area = ChildArea::fresh_in(&base, uid(), &key("run", "session", "session")).unwrap();
        for dir in [&area.home, &area.tmp] {
            std::fs::create_dir_all(dir.join("claude-1/images")).unwrap();
            std::fs::write(dir.join("claude-1/images/1.png"), b"png").unwrap();
            std::fs::write(dir.join("left"), b"x").unwrap();
        }

        area.clear().unwrap();

        for dir in [&area.work, &area.home, &area.tmp] {
            assert_empty_and_private(dir);
        }
    }

    // Given: an area name already taken by a directory others can enter, or by a link
    // When: a launch makes its directories
    // Then: it is refused and nothing is made through it
    #[test]
    fn an_area_that_is_not_private_or_is_a_link_is_refused() {
        let (_dir, base) = base();
        let area = base.join(format!("{AREA_PREFIX}{}", uid()));
        std::fs::create_dir(&area).unwrap();
        std::fs::set_permissions(&area, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ChildArea::fresh_in(&base, uid(), "k").is_err());

        std::fs::remove_dir(&area).unwrap();
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &area).unwrap();
        assert!(ChildArea::fresh_in(&base, uid(), "k").is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }
}

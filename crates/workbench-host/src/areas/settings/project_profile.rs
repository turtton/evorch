//! The role configuration a project selects: the view of it that the project dialog asks for
//! and the save that writes it.
//!
//! * The selection is the `role_profile` key of the project's own `config.toml`, written
//!   there and nowhere else. Clearing it removes the key; the project then follows the user
//!   configuration. A project that never selected anything is never given a file.
//! * The view is the one bounded read of that small file plus the names the last read of the
//!   user configuration found. It never loads the layered configuration.
//! * A save runs on the blocking pool under the writer lock. It reads the file once, quotes
//!   its revision, takes only names the user configuration defines now, builds the candidate
//!   text from the bytes it read, lets the layered save check it and the host compose the
//!   project's models from it, and only then replaces the file, after reading it a last time
//!   to see that nobody changed it meanwhile. Nothing is written before the models compose, so
//!   a failure leaves the project exactly as it was and there is nothing to put back.
//! * The project is reached by the path it was registered with (registration stored it canonical),
//!   which is never resolved again: it and the directories below it are opened from `/` one
//!   component at a time without following links. The file is read and replaced through the
//!   directory handle that was opened, and before the first write and again before the replacement
//!   the registered path is opened afresh and compared with the held handles by device and inode:
//!   a root or directory that moved, was swapped for a link or for a twin is a conflict, and
//!   nothing is written or published. The check and the rename are not one atomic step.
use super::store::{ProfileNames, SaveError, revision_of};
use crate::areas::ProjectModelsHook;
use config::{DEFAULT_ROLE_PROFILE, is_valid_role_profile_name};
#[cfg(unix)]
use rustix::fs::{AtFlags, FileType, Mode, OFlags, RenameFlags};
#[cfg(unix)]
use rustix::io::Errno;
#[cfg(windows)]
use std::fs::File as OwnedFd;
use std::io::{Read as _, Write as _};
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use windows_security::relative;
#[cfg(windows)]
type BorrowedFd<'a> = &'a OwnedFd;
#[cfg(windows)]
fn borrow(dir: &OwnedFd) -> BorrowedFd<'_> {
    dir
}
#[cfg(unix)]
fn borrow(dir: &OwnedFd) -> BorrowedFd<'_> {
    dir.as_fd()
}

#[cfg(windows)]
fn open_root(path: &Path) -> Result<OwnedFd, SaveError> {
    relative::open_root(path).map_err(|_| unreadable())
}
#[cfg(windows)]
fn open_below(parent: BorrowedFd<'_>, name: &str) -> Result<Option<OwnedFd>, SaveError> {
    match relative::open_directory(parent, Path::new(name)) {
        Ok(dir) => Ok(Some(dir)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(unreadable()),
    }
}
#[cfg(windows)]
fn same_entry(a: BorrowedFd<'_>, b: BorrowedFd<'_>) -> bool {
    matches!((windows_security::identity(a),windows_security::identity(b)),(Ok(a),Ok(b)) if a==b)
}
use workbench_protocol::namespaces::settings::{
    MAX_PROFILE_PROBLEM_BYTES, ProjectRoleProfileView, SettingsRevision,
};

/// The most of the project's file the view reads; a larger one is not shown.
const MAX_PROJECT_FILE_BYTES: u64 = 64 * 1024;

fn invalid(message: impl Into<String>) -> SaveError {
    SaveError::Invalid(message.into())
}

fn unreadable() -> SaveError {
    SaveError::Io("the project's configuration file could not be read".into())
}

/// The directories of `.agents/evorch/config.toml` and its file name.
fn config_components() -> (Vec<String>, String) {
    let relative = config::project_main_config_path(Path::new(""));
    let mut names: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let file = names.pop().unwrap_or_default();
    (names, file)
}

#[cfg(unix)]
fn open_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// One directory below `parent`, never through a link. `None` when it does not exist.
#[cfg(unix)]
fn open_below(parent: BorrowedFd<'_>, name: &str) -> Result<Option<OwnedFd>, SaveError> {
    match rustix::fs::openat(parent, name, open_flags(), Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => Err(invalid(
            "the project's configuration directory is a link or not a directory; \
             it must be a plain directory inside the project",
        )),
        Err(_) => Err(SaveError::Io(
            "the project directory could not be read".into(),
        )),
    }
}

/// The project root as one handle, opened from `/` one component at a time without following
/// a link. `registered` is the path the project was registered with (registration stored it
/// canonical): it is never resolved again, so a root, or an ancestor of it, that has become a
/// link is refused instead of being followed to a place that was never registered.
#[cfg(unix)]
fn open_root(registered: &Path) -> Result<OwnedFd, SaveError> {
    use std::path::Component;
    let unreadable = || SaveError::Io("the project directory could not be read".into());
    if !registered.is_absolute() {
        return Err(unreadable());
    }
    let mut current: Option<OwnedFd> = None;
    for component in registered.components() {
        let next = match component {
            Component::RootDir => {
                rustix::fs::open("/", open_flags(), Mode::empty()).map_err(|_| unreadable())?
            }
            Component::Normal(name) => {
                let parent = current.as_ref().ok_or_else(unreadable)?;
                match rustix::fs::openat(parent, name, open_flags(), Mode::empty()) {
                    Ok(fd) => fd,
                    Err(Errno::LOOP | Errno::NOTDIR) => {
                        return Err(invalid(
                            "the project's directory, or one above it, is a link or not a \
                             directory; it is not the directory the project was registered with",
                        ));
                    }
                    Err(_) => return Err(unreadable()),
                }
            }
            Component::Prefix(_) | Component::CurDir | Component::ParentDir => {
                return Err(unreadable());
            }
        };
        current = Some(next);
    }
    current.ok_or_else(unreadable)
}

/// Whether two handles are the same directory.
#[cfg(unix)]
fn same_entry(a: BorrowedFd<'_>, b: BorrowedFd<'_>) -> bool {
    match (rustix::fs::fstat(a), rustix::fs::fstat(b)) {
        (Ok(a), Ok(b)) => a.st_dev == b.st_dev && a.st_ino == b.st_ino,
        _ => false,
    }
}

/// That the registered path still leads to the handles this save holds: to the same root and,
/// when the save holds the directory of the file, to the same directory. Anything else (gone,
/// a link now, another directory, even one with the same text) is a conflict.
fn still_there(registered: &Path, root: &OwnedFd, dir: Option<&OwnedFd>) -> Result<(), SaveError> {
    let fresh = open_root(registered).map_err(|_| SaveError::Stale)?;
    if !same_entry(borrow(&fresh), borrow(root)) {
        return Err(SaveError::Stale);
    }
    if let Some(held) = dir {
        match open_config_dir(&fresh) {
            Ok(Some(now)) if same_entry(borrow(&now), borrow(held)) => {}
            _ => return Err(SaveError::Stale),
        }
    }
    Ok(())
}

/// Whether the project's own configuration would lie inside the core's configuration directory:
/// the project is that directory or below it, or the core's directory is below the project's
/// `.agents`. A project that merely contains the core's directory (a dotfiles repository) is
/// fine: what is written is `<root>/.agents/evorch/config.toml`.
fn overlaps(root: &Path, protected: &Path) -> bool {
    let protected = protected
        .canonicalize()
        .unwrap_or_else(|_| protected.to_path_buf());
    let (directories, _) = config_components();
    let own: PathBuf = directories
        .iter()
        .fold(root.to_path_buf(), |path, name| path.join(name));
    root.starts_with(&protected) || protected.starts_with(&own) || own.starts_with(&protected)
}

/// The directory that holds the project's `config.toml`, when it exists.
fn open_config_dir(root: &OwnedFd) -> Result<Option<OwnedFd>, SaveError> {
    let (directories, _) = config_components();
    let mut current: Option<OwnedFd> = None;
    for name in &directories {
        let parent = borrow(current.as_ref().unwrap_or(root));
        match open_below(parent, name)? {
            Some(next) => current = Some(next),
            None => return Ok(None),
        }
    }
    Ok(current)
}

/// The directory that holds the file, made on the way when it is not there yet.
fn open_or_create_config_dir(root: &OwnedFd) -> Result<OwnedFd, SaveError> {
    let (directories, _) = config_components();
    let mut current: Option<OwnedFd> = None;
    for name in &directories {
        let parent = borrow(current.as_ref().unwrap_or(root));
        let next = match open_below(parent, name)? {
            Some(next) => next,
            None => {
                #[cfg(windows)]
                match relative::create_directory(parent, Path::new(name)) {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(_) => return Err(unreadable()),
                }
                #[cfg(unix)]
                match rustix::fs::mkdirat(parent, name.as_str(), Mode::from_raw_mode(0o755)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(_) => {
                        return Err(SaveError::Io(
                            "the project's configuration directory could not be created".into(),
                        ));
                    }
                }
                open_below(parent, name)?.ok_or_else(|| {
                    SaveError::Io(
                        "the project's configuration directory could not be created".into(),
                    )
                })?
            }
        };
        current = Some(next);
    }
    current.ok_or_else(|| SaveError::Io("the project directory could not be read".into()))
}

/// The bytes of the file below `dir`; `None` when there is none. Only a plain file is read: a
/// link, a pipe or a device is refused without being opened for reading.
fn read_file(dir: Option<BorrowedFd<'_>>, file: &str) -> Result<Option<Vec<u8>>, SaveError> {
    let Some(dir) = dir else {
        return Ok(None);
    };
    #[cfg(windows)]
    let handle = match relative::open_file(dir, Path::new(file)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable()),
    };
    #[cfg(unix)]
    let handle = {
        let opened = rustix::fs::openat(
            dir,
            file,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        );
        let fd = match opened {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(invalid(
                    "the project's config.toml is a link; it must be a plain file",
                ));
            }
            Err(_) => return Err(unreadable()),
        };
        let status = rustix::fs::fstat(&fd).map_err(|_| unreadable())?;
        if FileType::from_raw_mode(status.st_mode) != FileType::RegularFile {
            return Err(invalid("the project's config.toml is not a plain file"));
        }
        std::fs::File::from(fd)
    };
    let mut bytes = Vec::new();
    handle
        .take(MAX_PROJECT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    if bytes.len() as u64 > MAX_PROJECT_FILE_BYTES {
        return Err(invalid("the project's configuration file is too large"));
    }
    Ok(Some(bytes))
}

/// The name a file's text selects. `Err` for text that is not TOML.
fn selected_in(text: &str) -> Result<Option<String>, ()> {
    let table: toml::Table = toml::from_str(text).map_err(|_| ())?;
    Ok(table
        .get("role_profile")
        .and_then(toml::Value::as_str)
        .map(str::to_owned))
}

fn bounded(mut text: String) -> String {
    let mut end = text.len().min(MAX_PROFILE_PROBLEM_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// What the project dialog shows for `root`; `None` when the file cannot be shown.
pub(super) fn view(
    root: &Path,
    protected: &Path,
    known: &ProfileNames,
) -> Option<ProjectRoleProfileView> {
    if overlaps(root, protected) {
        return None;
    }
    let root = open_root(root).ok()?;
    let dir = open_config_dir(&root).ok()?;
    let bytes = read_file(dir.as_ref().map(borrow), &config_components().1).ok()?;
    let revision = revision_of(bytes.as_deref().unwrap_or_default());
    let text = String::from_utf8(bytes.unwrap_or_default()).ok()?;
    let defined = |name: &str| known.names.iter().any(|known| known == name);
    let (selected, mut problem) = match selected_in(&text) {
        Ok(selected) => (selected, None),
        Err(()) => (
            None,
            Some("the project's config.toml cannot be read as TOML; fix it by hand".to_owned()),
        ),
    };
    let effective = match selected.as_deref() {
        Some(name) if defined(name) => name.to_owned(),
        Some(name) => {
            problem = Some(bounded(format!(
                "`{name}` is not a role configuration the user configuration defines; \
                 the project uses {DEFAULT_ROLE_PROFILE}"
            )));
            DEFAULT_ROLE_PROFILE.to_owned()
        }
        None => known
            .user_selected
            .clone()
            .filter(|name| defined(name))
            .unwrap_or_else(|| DEFAULT_ROLE_PROFILE.to_owned()),
    };
    Some(ProjectRoleProfileView {
        selected,
        effective,
        problem,
        candidates: known.names.clone(),
        revision,
    })
}

/// Writes the project's selection and applies it, or leaves everything as it was.
pub(super) fn save(
    store: &super::store::ConfigStore,
    registered: &Path,
    protected: &Path,
    expected: &SettingsRevision,
    profile: Option<&str>,
    apply: &ProjectModelsHook,
) -> Result<SettingsRevision, SaveError> {
    if overlaps(registered, protected) {
        return Err(invalid(
            "the project holds the core's own configuration; it cannot select a role configuration",
        ));
    }
    let root = open_root(registered)?;
    let (_, file) = config_components();
    let dir = open_config_dir(&root)?;
    let before = read_file(dir.as_ref().map(borrow), &file)?;
    let current = revision_of(before.as_deref().unwrap_or_default());
    if &current != expected {
        return Err(SaveError::Stale);
    }
    if let Some(name) = profile {
        if name == DEFAULT_ROLE_PROFILE || !is_valid_role_profile_name(name) {
            return Err(invalid(
                "a project selects a named role configuration, or none to follow the user configuration",
            ));
        }
        if !store
            .profile_names()
            .names
            .iter()
            .any(|known| known == name)
        {
            return Err(invalid(format!(
                "the user configuration defines no role configuration named `{name}`"
            )));
        }
    }
    let text = String::from_utf8(before.clone().unwrap_or_default())
        .map_err(|_| invalid("the project's configuration file is not text"))?;
    let selected = selected_in(&text).map_err(|()| {
        invalid("the project's config.toml cannot be read as TOML; fix it by hand")
    })?;
    if selected.as_deref() == profile {
        return Ok(current);
    }
    // The candidate is built from the bytes read above and checked and composed before
    // anything is written.
    let options = store.project_options(registered);
    let candidate = config::LayeredSaveContext::new(&options)
        .prepare_project_role_profile(registered, &text, profile)?;
    let publish = apply(registered, candidate.text()).map_err(|message| {
        invalid(format!(
            "the role configuration could not be used for new runs: {message}"
        ))
    })?;
    // Nothing is created before the registered path is seen to lead to the handles held here:
    // a root that moved while the models composed gets no `.agents/evorch` made in it.
    still_there(registered, &root, dir.as_ref())?;
    let dir = match dir {
        Some(dir) => dir,
        None => open_or_create_config_dir(&root)?,
    };
    commit(
        registered,
        &root,
        &dir,
        &file,
        candidate.text(),
        before.as_deref(),
        || {},
    )?;
    publish();
    Ok(revision_of(candidate.text().as_bytes()))
}

/// Replaces the file below `dir` with `text`, if it still holds `original` (`None`: is still
/// absent) and the registered path still leads to the root and directory held. The new text is
/// written beside it first and the checks are made last, as close to the replacement as the
/// file system allows; `prepared` runs between the two (a seam for tests). This is not one
/// atomic step: a process that swaps the directory after the last check can still be followed.
fn commit(
    registered: &Path,
    root: &OwnedFd,
    held: &OwnedFd,
    file: &str,
    text: &str,
    original: Option<&[u8]>,
    prepared: impl FnOnce(),
) -> Result<(), SaveError> {
    let dir = borrow(held);
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temporary = format!(
        ".{file}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    fn io<E>(_: E) -> SaveError {
        SaveError::Io("the project's configuration file could not be written".into())
    }
    #[cfg(windows)]
    let mut handle = relative::create_new(dir, Path::new(&temporary)).map_err(io)?;
    #[cfg(unix)]
    let fd = rustix::fs::openat(
        dir,
        temporary.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(io)?;
    let discard = |error| {
        #[cfg(windows)]
        let _ = relative::remove(dir, Path::new(&temporary));
        #[cfg(unix)]
        let _ = rustix::fs::unlinkat(dir, temporary.as_str(), AtFlags::empty());
        error
    };
    #[cfg(unix)]
    let mut handle = std::fs::File::from(fd);
    let written = handle
        .write_all(text.as_bytes())
        .and_then(|()| handle.sync_all());
    drop(handle);
    written.map_err(|error| discard(io(error)))?;
    prepared();
    still_there(registered, root, Some(held)).map_err(discard)?;
    let now = read_file(Some(dir), file).map_err(discard)?;
    if now.as_deref() != original {
        return Err(discard(SaveError::Stale));
    }
    #[cfg(windows)]
    let renamed = relative::rename_with(
        dir,
        Path::new(&temporary),
        Path::new(file),
        original.is_some(),
    );
    #[cfg(unix)]
    let renamed = match original {
        // A file that was absent is not replaced by one somebody created meanwhile.
        None => {
            rustix::fs::renameat_with(dir, temporary.as_str(), dir, file, RenameFlags::NOREPLACE)
        }
        Some(_) => rustix::fs::renameat(dir, temporary.as_str(), dir, file),
    };
    match renamed {
        Ok(()) => Ok(()),
        #[cfg(unix)]
        Err(Errno::EXIST) => Err(discard(SaveError::Stale)),
        #[cfg(windows)]
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(discard(SaveError::Stale)),
        Err(error) => Err(discard(io(error))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Held {
        root: OwnedFd,
        dir: OwnedFd,
    }

    fn project(base: &Path) -> (PathBuf, Held) {
        let registered = base.join("project");
        let directory = registered.join(".agents").join("evorch");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("config.toml"), "# mine\n").unwrap();
        let root = open_root(&registered).unwrap();
        let dir = open_config_dir(&root).unwrap().unwrap();
        (registered, Held { root, dir })
    }

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn commit_with(
        registered: &Path,
        held: &Held,
        prepared: impl FnOnce(),
    ) -> Result<(), SaveError> {
        commit(
            registered,
            &held.root,
            &held.dir,
            "config.toml",
            "role_profile = \"cheap\"\n",
            Some(b"# mine\n"),
            prepared,
        )
    }

    // Given: a replacement written beside the file
    // When: the project's root is moved away (and another directory put in its place) after
    //       that, and when only its configuration directory is replaced by a twin
    // Then: neither is committed: the answer is a conflict, the original text stays where it
    //       is, and no temporary file is left in the directory that was held
    #[test]
    fn a_swap_after_the_replacement_was_prepared_is_not_committed() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let (registered, held) = project(&base);
        let moved = base.join("moved");
        let held_dir = registered.join(".agents").join("evorch");
        let result = commit_with(&registered, &held, || {
            std::fs::rename(&registered, &moved).unwrap();
            std::fs::create_dir(&registered).unwrap();
        });
        assert!(matches!(result, Err(SaveError::Stale)));
        let old = moved.join(".agents").join("evorch");
        assert_eq!(names(&old), ["config.toml"]);
        assert_eq!(
            std::fs::read_to_string(old.join("config.toml")).unwrap(),
            "# mine\n"
        );
        assert!(names(&registered).is_empty());
        assert!(!held_dir.exists());

        let base2 = tempfile::tempdir().unwrap();
        let base2 = base2.path().canonicalize().unwrap();
        let (registered, held) = project(&base2);
        let result = commit_with(&registered, &held, || {
            std::fs::rename(registered.join(".agents"), registered.join(".agents-old")).unwrap();
            let directory = registered.join(".agents").join("evorch");
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("config.toml"), "# mine\n").unwrap();
        });
        assert!(matches!(result, Err(SaveError::Stale)));
        let old = registered.join(".agents-old").join("evorch");
        assert_eq!(names(&old), ["config.toml"]);
        assert_eq!(
            names(&registered.join(".agents").join("evorch")),
            ["config.toml"]
        );
        assert_eq!(
            std::fs::read_to_string(registered.join(".agents/evorch/config.toml")).unwrap(),
            "# mine\n"
        );
    }

    // Given: nothing moved
    // When: the replacement is committed
    // Then: the file holds the new text and no temporary file remains
    #[test]
    fn an_undisturbed_commit_replaces_the_file() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let (registered, held) = project(&base);
        commit_with(&registered, &held, || {}).unwrap();
        let directory = registered.join(".agents").join("evorch");
        assert_eq!(names(&directory), ["config.toml"]);
        assert_eq!(
            std::fs::read_to_string(directory.join("config.toml")).unwrap(),
            "role_profile = \"cheap\"\n"
        );
    }
}

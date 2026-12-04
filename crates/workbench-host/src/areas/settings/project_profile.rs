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
//! * The project's directories are opened from its root one component at a time without
//!   following links, and the file is read and replaced through the directory handle that was
//!   opened: a directory swapped for a link after the check is not followed.
use super::store::{ProfileNames, SaveError, revision_of};
use crate::areas::ProjectModelsHook;
use config::{DEFAULT_ROLE_PROFILE, is_valid_role_profile_name};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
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

fn open_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// One directory below `parent`, never through a link. `None` when it does not exist.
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

/// The project root as one handle, so that the directories below it are found from there.
fn open_root(root: &Path) -> Result<(PathBuf, OwnedFd), SaveError> {
    let root = root
        .canonicalize()
        .map_err(|_| SaveError::Io("the project directory could not be read".into()))?;
    let fd = rustix::fs::open(&root, open_flags(), Mode::empty())
        .map_err(|_| SaveError::Io("the project directory could not be read".into()))?;
    Ok((root, fd))
}

/// The directory that holds the project's `config.toml`, when it exists.
fn open_config_dir(root: &OwnedFd) -> Result<Option<OwnedFd>, SaveError> {
    let (directories, _) = config_components();
    let mut current: Option<OwnedFd> = None;
    for name in &directories {
        let parent = current.as_ref().map_or_else(|| root.as_fd(), AsFd::as_fd);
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
        let parent = current.as_ref().map_or_else(|| root.as_fd(), AsFd::as_fd);
        let next = match open_below(parent, name)? {
            Some(next) => next,
            None => {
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
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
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
pub(super) fn view(root: &Path, known: &ProfileNames) -> Option<ProjectRoleProfileView> {
    let (_, root) = open_root(root).ok()?;
    let dir = open_config_dir(&root).ok()?;
    let bytes = read_file(dir.as_ref().map(AsFd::as_fd), &config_components().1).ok()?;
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
    root: &Path,
    expected: &SettingsRevision,
    profile: Option<&str>,
    apply: &ProjectModelsHook,
) -> Result<SettingsRevision, SaveError> {
    let (root_path, root) = open_root(root)?;
    let (_, file) = config_components();
    let dir = open_config_dir(&root)?;
    let before = read_file(dir.as_ref().map(AsFd::as_fd), &file)?;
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
    let options = store.project_options(&root_path);
    let candidate = config::LayeredSaveContext::new(&options)
        .prepare_project_role_profile(&root_path, &text, profile)?;
    let publish = apply(&root_path, candidate.text()).map_err(|message| {
        invalid(format!(
            "the role configuration could not be used for new runs: {message}"
        ))
    })?;
    let dir = match dir {
        Some(dir) => dir,
        None => open_or_create_config_dir(&root)?,
    };
    replace(dir.as_fd(), &file, candidate.text(), before.as_deref())?;
    publish();
    Ok(revision_of(candidate.text().as_bytes()))
}

/// Replaces the file below `dir` with `text`, if it still holds `original` (`None`: is still
/// absent). The new text is written beside it first, so that what is checked last is read as
/// close to the replacement as the file system allows.
fn replace(
    dir: BorrowedFd<'_>,
    file: &str,
    text: &str,
    original: Option<&[u8]>,
) -> Result<(), SaveError> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temporary = format!(
        ".{file}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    fn io<E>(_: E) -> SaveError {
        SaveError::Io("the project's configuration file could not be written".into())
    }
    let fd = rustix::fs::openat(
        dir,
        temporary.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(io)?;
    let discard = |error| {
        let _ = rustix::fs::unlinkat(dir, temporary.as_str(), AtFlags::empty());
        error
    };
    let mut handle = std::fs::File::from(fd);
    handle
        .write_all(text.as_bytes())
        .and_then(|()| handle.sync_all())
        .map_err(|error| discard(io(error)))?;
    drop(handle);
    let now = read_file(Some(dir), file).map_err(discard)?;
    if now.as_deref() != original {
        return Err(discard(SaveError::Stale));
    }
    let renamed = match original {
        // A file that was absent is not replaced by one somebody created meanwhile.
        None => {
            rustix::fs::renameat_with(dir, temporary.as_str(), dir, file, RenameFlags::NOREPLACE)
        }
        Some(_) => rustix::fs::renameat(dir, temporary.as_str(), dir, file),
    };
    match renamed {
        Ok(()) => Ok(()),
        Err(Errno::EXIST) => Err(discard(SaveError::Stale)),
        Err(error) => Err(discard(io(error))),
    }
}

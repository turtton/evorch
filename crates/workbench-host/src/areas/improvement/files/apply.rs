//! Writes a confirmed edit into one file without replacing bytes it did not read.
//!
//! Windows pins the directory chain and validates the original bytes inside
//! a single NTFS transaction. Without TxF the edit is refused.
//!
//! On Unix the file's directory is reached from `/`, one element at a time and never through a link
//! (`sandbox::pinned`), so a link below the allowed root, or one that replaced the root or
//! anything above it, is not followed. Every check and the write go through the descriptor of
//! that directory. Just before the names are exchanged, and again right after, the directory is
//! looked for by the same path and must be the one that is held: one that moved away in between
//! has the exchange undone and the apply refused. The result is built beside the file and the
//! two names are exchanged in one step; the file that was there is then read once more, so an
//! edit saved by someone else after the last check is put back rather than lost. Where names
//! cannot be exchanged in one step nothing is written.
//!
//! Known limit, accepted by the user (question-69c716fd6b2b392b857c7a740ca50918): the file that
//! was replaced is not kept. A program that opened it before the exchange and saves into that
//! same file after the host's last read of it writes to a file that no longer has a name; its
//! content is lost, and the host cannot see it. POSIX gives no way to rule this out, and the
//! alternative (leaving a hidden copy beside every edited file) was declined. The checks before
//! and after the exchange only narrow the window.
//!
//! Second known limit, accepted by the user in the same way (question-5a0e66ba0310a9d770b60e4daeca8609):
//! the directory can still move out of the allowed root between the last look at it and the
//! exchange. If the host also stops right after the exchange, the result stays in the moved
//! directory, outside the root, and a restart cannot tell it from an edit that never began.
//! Where the host keeps running, the exchange is undone, or reported as unresolved when that
//! cannot be shown.
#[cfg(unix)]
use std::cell::Cell;
#[cfg(windows)]
use std::fs::File as OwnedFd;
#[cfg(unix)]
use std::io::Write;
use std::io::{self, Read};
#[cfg(windows)]
fn read_regular(dir: &OwnedFd, name: &str) -> io::Result<Option<Seen>> {
    let file = match windows_security::relative::open_file(dir, Path::new(name)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let identity = windows_security::identity(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= MAX_BYTES).then_some(Seen { bytes, identity }))
}
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::path::Path;

use sandbox::boundary::PathAccess;
use sandbox::pinned::TargetSelection;

#[cfg(unix)]
use rustix::fs::{AtFlags, FileType, Mode, OFlags, fchmod, fstat, fsync, openat, unlinkat};
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use rustix::fs::{RenameFlags, renameat_with};
use storage::file_proposals::apply_edits;
use storage::file_proposals::{FileEditRange, content_hash};

/// The most a file the host will read for an apply may hold; a proposal was only ever made
/// from a file well under it.
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Written {
    /// The file now holds the previewed bytes.
    Done,
    /// The file was not the one the proposal was made from; nothing was changed.
    Stale(&'static str),
    /// Names cannot be exchanged safely here; nothing was changed.
    Unsupported,
    /// Another edit was saved while the result was being switched in. It is kept in the
    /// file of this name, beside the original, because it could not be put back with
    /// certainty.
    #[cfg(unix)]
    Kept(String),
    /// The directory moved away from where it was reviewed after the names were exchanged,
    /// and the exchange could not be shown to be undone. The directory may hold the result in
    /// place of the file; it is neither a success nor a refusal.
    #[cfg(unix)]
    Unresolved(String),
}

struct Seen {
    bytes: Vec<u8>,
    #[cfg(windows)]
    identity: (u64, u64),
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    mode: u32,
}

/// The directory of the file `relative` of `anchor` and the file's name in it, reached from `/`
/// one element at a time and never through a link (the walk of `sandbox::pinned`), so neither
/// a link below the anchor nor one that replaced the anchor or anything above it is followed.
/// `None` when anything on the way is gone, is not a plain directory or is a link.
fn open_parent(anchor: &Path, relative: &Path) -> io::Result<Option<(OwnedFd, String)>> {
    let Some(selection) =
        TargetSelection::select_within(anchor, PathAccess::ReadWrite, &anchor.join(relative))
    else {
        return Ok(None);
    };
    match selection.open_entry() {
        Ok(entry) => {
            let Some(name) = entry.name().to_str().map(str::to_owned) else {
                return Ok(None);
            };
            let parent = entry.parent().try_clone()?;
            Ok(Some((parent, name)))
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Whether the directory held as `dir` is still the one `relative` of `anchor` leads to now.
#[cfg(unix)]
fn parent_is_in_place(dir: &OwnedFd, anchor: &Path, relative: &Path) -> io::Result<bool> {
    let Some((current, _)) = open_parent(anchor, relative)? else {
        return Ok(false);
    };
    let (held, now) = (fstat(dir)?, fstat(&current)?);
    Ok((held.st_dev, held.st_ino) == (now.st_dev, now.st_ino))
}

/// The bytes of the regular file `name` of `dir`. `Ok(None)` when it is missing or is anything
/// but a regular file (a link included).
#[cfg(unix)]
fn read_regular(dir: &OwnedFd, name: &str) -> io::Result<Option<Seen>> {
    let fd = match openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Ok(None);
    }
    Ok(Some(Seen {
        bytes,
        device: stat.st_dev as u64,
        inode: stat.st_ino as u64,
        mode: stat.st_mode as u32,
    }))
}

/// The digest of the file `relative` of `anchor` as it is now, or `None` when it is not a
/// readable regular file. Used to account for an apply that did not finish; it never writes.
pub(super) fn digest_of(anchor: &Path, relative: &Path) -> io::Result<Option<String>> {
    let Some((dir, name)) = open_parent(anchor, relative)? else {
        return Ok(None);
    };
    Ok(read_regular(&dir, &name)?.map(|seen| content_hash(&seen.bytes)))
}

/// The text of the file `relative` of `anchor`, or `None` when it is not a readable UTF-8
/// regular file.
pub(super) fn read_text(anchor: &Path, relative: &Path) -> io::Result<Option<String>> {
    let Some((dir, name)) = open_parent(anchor, relative)? else {
        return Ok(None);
    };
    Ok(read_regular(&dir, &name)?.and_then(|seen| String::from_utf8(seen.bytes).ok()))
}

/// The points of a write a test uses to act in the windows between its steps.
#[derive(Default)]
pub(super) struct Hooks<'a> {
    /// After the result is built, before the last look at the file.
    pub before_check: Option<Box<dyn FnOnce() + 'a>>,
    /// After the last look, before the directory is looked for again.
    pub after_check: Option<Box<dyn FnOnce() + 'a>>,
    /// After the directory was found in place, before the names are exchanged.
    pub before_exchange: Option<Box<dyn FnOnce() + 'a>>,
    /// After the names were exchanged, before the previous file is inspected.
    pub after_exchange: Option<Box<dyn FnOnce() + 'a>>,
}

#[cfg(unix)]
type Exchange<'a> = &'a dyn Fn(&OwnedFd, &str, &str) -> rustix::io::Result<()>;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn exchange_names(dir: &OwnedFd, one: &str, other: &str) -> rustix::io::Result<()> {
    renameat_with(dir, one, dir, other, RenameFlags::EXCHANGE)
}

#[cfg(all(unix, not(any(target_os = "linux", target_vendor = "apple"))))]
fn exchange_names(_: &OwnedFd, _: &str, _: &str) -> rustix::io::Result<()> {
    Err(rustix::io::Errno::NOSYS)
}

/// What the file `relative` of `anchor` becomes under `edits`, written only if it still is
/// the file with `base_hash`.
pub(super) fn write_exact(
    anchor: &Path,
    relative: &Path,
    token: &str,
    base_hash: &str,
    after_hash: &str,
    edits: &[FileEditRange],
    hooks: Hooks<'_>,
) -> io::Result<Written> {
    write_with(
        anchor,
        relative,
        token,
        base_hash,
        after_hash,
        edits,
        hooks,
        #[cfg(unix)]
        &exchange_names,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_with(
    anchor: &Path,
    relative: &Path,
    token: &str,
    base_hash: &str,
    after_hash: &str,
    edits: &[FileEditRange],
    hooks: Hooks<'_>,
    #[cfg(unix)] exchange: Exchange<'_>,
) -> io::Result<Written> {
    let Some((dir, name)) = open_parent(anchor, relative)? else {
        return Ok(Written::Stale(
            "the file is no longer where it was reviewed",
        ));
    };
    let Some(first) = read_regular(&dir, &name)? else {
        return Ok(Written::Stale("the file is no longer a regular file"));
    };
    if content_hash(&first.bytes) != base_hash {
        return Ok(Written::Stale("the file changed after it was reviewed"));
    }
    let Ok(text) = String::from_utf8(first.bytes.clone()) else {
        return Ok(Written::Stale("the file is not UTF-8"));
    };
    let Some(after) = apply_edits(&text, edits) else {
        return Ok(Written::Stale("the edits no longer fit the file"));
    };
    if content_hash(after.as_bytes()) != after_hash {
        return Ok(Written::Stale("the edits do not give the previewed result"));
    }

    #[cfg(windows)]
    {
        use windows_security::relative::{Update, replace_if_unchanged};
        let _ = token;
        for hook in [hooks.before_check, hooks.after_check, hooks.before_exchange]
            .into_iter()
            .flatten()
        {
            hook();
        }
        match replace_if_unchanged(
            &anchor.join(relative),
            &dir,
            first.identity,
            &first.bytes,
            after.as_bytes(),
        )? {
            Update::Committed => {
                if let Some(hook) = hooks.after_exchange {
                    hook();
                }
                Ok(Written::Done)
            }
            Update::Changed => Ok(Written::Stale(
                "the file changed while it was being written",
            )),
            Update::Unsupported => Ok(Written::Unsupported),
        }
    }
    #[cfg(unix)]
    {
        let temp = format!(".{name}.evorch-{token}.tmp");
        let created = openat(
            &dir,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?;
        // Set once the names were exchanged: from then on the temporary name may hold a file that
        // is not ours, and only `switch` decides whether it may be removed.
        let exchanged = Cell::new(false);
        let outcome = (|| -> io::Result<Written> {
            fchmod(&created, Mode::from_raw_mode((first.mode & 0o7777) as _))?;
            let mut file = std::fs::File::from(created);
            file.write_all(after.as_bytes())?;
            file.flush()?;
            fsync(&file)?;
            drop(file);
            if let Some(hook) = hooks.before_check {
                hook();
            }
            // Last look at the name: someone else may have written to it meanwhile.
            match read_regular(&dir, &name)? {
                Some(now)
                    if content_hash(&now.bytes) == base_hash
                        && (now.device, now.inode) == (first.device, first.inode) => {}
                _ => {
                    return Ok(Written::Stale(
                        "the file changed while it was being written",
                    ));
                }
            }
            if let Some(hook) = hooks.after_check {
                hook();
            }
            if let Some(hook) = hooks.before_exchange {
                hook();
            }
            switch(
                &dir,
                &temp,
                &name,
                &|| parent_is_in_place(&dir, anchor, relative).unwrap_or(false),
                (base_hash, after_hash),
                exchange,
                &exchanged,
                hooks.after_exchange,
            )
        })();
        if !exchanged.get() {
            // Nothing was exchanged: the temporary name holds only the result we built.
            let _ = unlinkat(&dir, temp.as_str(), AtFlags::empty());
        }
        if matches!(outcome, Ok(Written::Done))
            && let Ok(directory) = openat(
                &dir,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
        {
            let _ = fsync(&directory);
        }
        outcome
    }
}

/// Exchanges the result with the file and inspects what was there. The directory is looked for
/// once more just before the exchange; one that is not where it was reviewed is not touched. The
/// temporary name is removed only when it is shown to hold the original or our own result.
#[allow(clippy::too_many_arguments)]
#[cfg(unix)]
fn switch(
    dir: &OwnedFd,
    temp: &str,
    name: &str,
    in_place: &dyn Fn() -> bool,
    (base_hash, after_hash): (&str, &str),
    exchange: Exchange<'_>,
    exchanged: &Cell<bool>,
    after_exchange: Option<Box<dyn FnOnce() + '_>>,
) -> io::Result<Written> {
    if !in_place() {
        return Ok(Written::Stale(
            "the file's directory moved while it was being written",
        ));
    }
    match exchange(dir, temp, name) {
        Ok(()) => exchanged.set(true),
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP) => {
            return Ok(Written::Unsupported);
        }
        Err(error) => return Err(error.into()),
    }
    if let Some(hook) = after_exchange {
        hook();
    }
    // The name now holds the result and the temporary name the file that was there. The result
    // counts only if the directory is still where it was reviewed: one that moved took the
    // write with it, so the exchange is undone, and what could not be shown undone is reported
    // as unresolved, never as a success or a refusal.
    let moved = !in_place();
    let previous = read_regular(dir, temp);
    if !moved {
        let seen = previous
            .as_ref()
            .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
        if seen
            .as_ref()
            .is_some_and(|previous| content_hash(&previous.bytes) == base_hash)
        {
            unlinkat(dir, temp, AtFlags::empty())?;
            return Ok(Written::Done);
        }
    }
    // Someone saved in the last instant, or the directory moved: give the file its name back.
    let unresolved = |why: &str| Ok(Written::Unresolved(format!("{why} ({temp})")));
    if exchange(dir, temp, name).is_err() {
        return if moved {
            unresolved("the exchange in the moved directory could not be undone")
        } else {
            Ok(Written::Kept(temp.to_owned()))
        };
    }
    let ours = read_regular(dir, temp);
    let ours_is_result = matches!(&ours, Ok(Some(ours)) if content_hash(&ours.bytes) == after_hash);
    if moved && (previous.is_err() || !matches!(&previous, Ok(Some(_)))) {
        // What was exchanged out could not be read, so it was not shown to be the original.
        if ours_is_result {
            let _ = unlinkat(dir, temp, AtFlags::empty());
        }
        return unresolved(
            "the file in the moved directory could not be checked after the exchange",
        );
    }
    if ours_is_result {
        unlinkat(dir, temp, AtFlags::empty())?;
        return Ok(Written::Stale(if moved {
            "the file's directory moved while it was being written"
        } else {
            "the file changed while it was being written; the newer edit is kept"
        }));
    }
    if moved {
        return unresolved("the result in the moved directory could not be checked");
    }
    // The name held another newer file, now under the temporary name: swap again so the
    // newest file has its name, and keep the one it displaced beside it.
    let _ = exchange(dir, temp, name);
    Ok(Written::Kept(temp.to_owned()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use storage::file_proposals::FileEditRange;

    fn edit(original: &str, text: &str) -> FileEditRange {
        FileEditRange {
            start: 0,
            end: original.len(),
            original: original.into(),
            text: text.into(),
        }
    }

    struct Case {
        dir: tempfile::TempDir,
        base: String,
        after: String,
        edits: Vec<FileEditRange>,
    }

    fn case(content: &str, original: &str, text: &str) -> Case {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), content).unwrap();
        let edits = vec![edit(original, text)];
        let after = apply_edits(content, &edits).unwrap();
        Case {
            dir,
            base: content_hash(content.as_bytes()),
            after: content_hash(after.as_bytes()),
            edits,
        }
    }

    impl Case {
        fn path(&self) -> std::path::PathBuf {
            self.dir.path().join("AGENTS.md")
        }
        fn write(&self, hook: impl FnOnce()) -> Written {
            self.write_hooked(Hooks {
                before_check: Some(Box::new(hook)),
                ..Hooks::default()
            })
        }
        fn write_hooked(&self, hooks: Hooks<'_>) -> Written {
            write_exact(
                self.dir.path(),
                Path::new("AGENTS.md"),
                "t1",
                &self.base,
                &self.after,
                &self.edits,
                hooks,
            )
            .unwrap()
        }
        fn leftovers(&self) -> Vec<String> {
            std::fs::read_dir(self.dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name != "AGENTS.md")
                .collect()
        }
    }

    #[test]
    fn the_previewed_bytes_replace_the_file_and_nothing_is_left_behind() {
        let case = case("old rule\n\nkeep\n", "old rule", "new rule");
        assert_eq!(case.write(|| {}), Written::Done);
        assert_eq!(
            std::fs::read_to_string(case.path()).unwrap(),
            "new rule\n\nkeep\n"
        );
        assert!(case.leftovers().is_empty(), "{:?}", case.leftovers());
    }

    #[test]
    fn a_file_changed_before_the_write_is_left_alone() {
        let case = case("old rule\n", "old rule", "new rule");
        std::fs::write(case.path(), "someone else's edit\n").unwrap();
        assert!(matches!(case.write(|| {}), Written::Stale(_)));
        assert_eq!(
            std::fs::read_to_string(case.path()).unwrap(),
            "someone else's edit\n"
        );
        assert!(case.leftovers().is_empty());
    }

    #[test]
    fn an_edit_made_while_the_result_is_built_is_kept() {
        let case = case("old rule\n", "old rule", "new rule");
        let path = case.path();
        let written = case.write(|| std::fs::write(&path, "typed meanwhile\n").unwrap());
        assert!(matches!(written, Written::Stale(_)));
        assert_eq!(
            std::fs::read_to_string(case.path()).unwrap(),
            "typed meanwhile\n"
        );
        assert!(case.leftovers().is_empty());
    }

    #[test]
    fn a_link_in_place_of_the_file_is_never_followed_or_replaced() {
        let case = case("old rule\n", "old rule", "new rule");
        let elsewhere = case.dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "old rule\n").unwrap();
        std::fs::remove_file(case.path()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, case.path()).unwrap();
        assert!(matches!(case.write(|| {}), Written::Stale(_)));
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "old rule\n");
        assert!(std::fs::symlink_metadata(case.path()).unwrap().is_symlink());
    }

    #[test]
    fn the_mode_of_the_file_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let case = case("old rule\n", "old rule", "new rule");
        std::fs::set_permissions(case.path(), std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(case.write(|| {}), Written::Done);
        let mode = std::fs::metadata(case.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o640);
    }

    #[test]
    fn the_digest_of_a_missing_or_linked_file_is_none() {
        let case = case("x\n", "x", "y");
        assert!(
            digest_of(case.dir.path(), Path::new("AGENTS.md"))
                .unwrap()
                .is_some()
        );
        std::fs::remove_file(case.path()).unwrap();
        assert!(
            digest_of(case.dir.path(), Path::new("AGENTS.md"))
                .unwrap()
                .is_none()
        );
    }

    fn leftover_contents(case: &Case) -> Vec<String> {
        case.leftovers()
            .into_iter()
            .map(|name| std::fs::read_to_string(case.dir.path().join(name)).unwrap())
            .collect()
    }

    #[test]
    fn an_edit_saved_after_the_last_look_is_put_back_and_never_lost() {
        let case = case("old rule\n", "old rule", "new rule");
        let path = case.path();
        let written = case.write_hooked(Hooks {
            after_check: Some(Box::new(|| {
                std::fs::write(&path, "saved in the last instant\n").unwrap();
            })),
            ..Hooks::default()
        });
        assert!(matches!(written, Written::Stale(_)), "{written:?}");
        assert_eq!(
            std::fs::read_to_string(case.path()).unwrap(),
            "saved in the last instant\n"
        );
        assert!(case.leftovers().is_empty(), "{:?}", case.leftovers());
    }

    #[test]
    fn a_second_save_during_the_restore_keeps_both_files_and_removes_neither() {
        let case = case("old rule\n", "old rule", "new rule");
        let path = case.path();
        let other = case.dir.path().join("editor-swap");
        let written = case.write_hooked(Hooks {
            after_check: Some(Box::new(|| {
                std::fs::write(&path, "first edit\n").unwrap();
            })),
            after_exchange: Some(Box::new(|| {
                // An editor saves by renaming a new file over the name, replacing the result.
                std::fs::write(&other, "second edit\n").unwrap();
                std::fs::rename(&other, &path).unwrap();
            })),
            before_check: None,
            before_exchange: None,
        });
        let Written::Kept(kept) = written else {
            panic!("{written:?}")
        };
        assert_eq!(
            std::fs::read_to_string(case.path()).unwrap(),
            "second edit\n",
            "the newest file has the name"
        );
        assert_eq!(
            std::fs::read_to_string(case.dir.path().join(&kept)).unwrap(),
            "first edit\n",
            "the file it displaced is kept beside it"
        );
        assert_eq!(leftover_contents(&case), ["first edit\n"]);
    }

    #[test]
    fn where_names_cannot_be_exchanged_nothing_is_written() {
        let case = case("old rule\n", "old rule", "new rule");
        let refused = |_: &OwnedFd, _: &str, _: &str| Err(rustix::io::Errno::INVAL);
        let written = write_with(
            case.dir.path(),
            Path::new("AGENTS.md"),
            "t1",
            &case.base,
            &case.after,
            &case.edits,
            Hooks::default(),
            &refused,
        )
        .unwrap();
        assert_eq!(written, Written::Unsupported);
        assert_eq!(std::fs::read_to_string(case.path()).unwrap(), "old rule\n");
        assert!(case.leftovers().is_empty(), "{:?}", case.leftovers());
    }

    #[test]
    fn a_directory_swapped_for_a_link_on_the_way_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (inside, elsewhere) = (dir.path().join("root"), dir.path().join("elsewhere"));
        std::fs::create_dir_all(inside.join("skills")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        // The same bytes, so only the path decides which file is written.
        std::fs::write(elsewhere.join("SKILL.md"), "old rule\n").unwrap();
        std::os::unix::fs::symlink(&elsewhere, inside.join("skills/release")).unwrap();
        let edits = vec![edit("old rule", "new rule")];
        let (base, after) = (content_hash(b"old rule\n"), content_hash(b"new rule\n"));
        let written = write_exact(
            &inside,
            Path::new("skills/release/SKILL.md"),
            "t1",
            &base,
            &after,
            &edits,
            Hooks::default(),
        )
        .unwrap();
        assert!(matches!(written, Written::Stale(_)), "{written:?}");
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("SKILL.md")).unwrap(),
            "old rule\n"
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
    }

    /// A tree with the reviewed file under `root/skills/release`, and the same bytes under
    /// `elsewhere`, so only the path decides which of them is written.
    struct Tree {
        dir: tempfile::TempDir,
    }

    impl Tree {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("outer/root");
            std::fs::create_dir_all(root.join("skills/release")).unwrap();
            std::fs::create_dir_all(dir.path().join("elsewhere/root/skills/release")).unwrap();
            for place in [&root, &dir.path().join("elsewhere/root")] {
                std::fs::write(place.join("skills/release/SKILL.md"), "old rule\n").unwrap();
            }
            Self { dir }
        }

        fn root(&self) -> std::path::PathBuf {
            self.dir.path().join("outer/root")
        }

        fn write(&self, hooks: Hooks<'_>) -> Written {
            write_exact(
                &self.root(),
                Path::new("skills/release/SKILL.md"),
                "t1",
                &content_hash(b"old rule\n"),
                &content_hash(b"new rule\n"),
                &[edit("old rule", "new rule")],
                hooks,
            )
            .unwrap()
        }

        fn bytes(&self, relative: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(relative)).unwrap()
        }

        fn files_in(&self, relative: &str) -> usize {
            std::fs::read_dir(self.dir.path().join(relative))
                .unwrap()
                .count()
        }
    }

    #[test]
    fn a_directory_moved_out_of_the_root_before_the_check_is_not_written() {
        let tree = Tree::new();
        let written = tree.write(Hooks {
            before_check: Some(Box::new(|| {
                let skills = tree.root().join("skills");
                std::fs::rename(skills.join("release"), tree.dir.path().join("moved")).unwrap();
                std::os::unix::fs::symlink(
                    tree.dir.path().join("elsewhere/root/skills/release"),
                    skills.join("release"),
                )
                .unwrap();
            })),
            ..Hooks::default()
        });
        assert!(matches!(written, Written::Stale(_)), "{written:?}");
        assert_eq!(tree.bytes("moved/SKILL.md"), "old rule\n");
        assert_eq!(
            tree.bytes("elsewhere/root/skills/release/SKILL.md"),
            "old rule\n"
        );
        assert_eq!(tree.files_in("moved"), 1, "no temporary file is left in it");
        assert_eq!(tree.files_in("elsewhere/root/skills/release"), 1);
    }

    #[test]
    fn a_directory_moved_between_the_check_and_the_exchange_is_not_exchanged_at_all() {
        let tree = Tree::new();
        let written = tree.write(Hooks {
            before_exchange: Some(Box::new(|| {
                std::fs::rename(
                    tree.root().join("skills/release"),
                    tree.dir.path().join("moved"),
                )
                .unwrap();
            })),
            ..Hooks::default()
        });
        assert!(matches!(written, Written::Stale(_)), "{written:?}");
        assert_eq!(
            tree.bytes("moved/SKILL.md"),
            "old rule\n",
            "nothing was written there, not even for an instant"
        );
        assert_eq!(tree.files_in("moved"), 1, "no temporary file is left in it");
        assert_eq!(
            tree.bytes("elsewhere/root/skills/release/SKILL.md"),
            "old rule\n"
        );
    }

    #[test]
    fn a_link_put_in_place_of_a_directory_above_the_root_is_not_followed() {
        let tree = Tree::new();
        let written = tree.write(Hooks {
            before_check: Some(Box::new(|| {
                std::fs::rename(
                    tree.dir.path().join("outer"),
                    tree.dir.path().join("outer-moved"),
                )
                .unwrap();
                std::os::unix::fs::symlink(
                    tree.dir.path().join("elsewhere"),
                    tree.dir.path().join("outer"),
                )
                .unwrap();
            })),
            ..Hooks::default()
        });
        assert!(matches!(written, Written::Stale(_)), "{written:?}");
        assert_eq!(
            tree.bytes("elsewhere/root/skills/release/SKILL.md"),
            "old rule\n"
        );
        assert_eq!(tree.files_in("elsewhere/root/skills/release"), 1);
        assert_eq!(
            tree.bytes("outer-moved/root/skills/release/SKILL.md"),
            "old rule\n"
        );
    }

    #[test]
    fn a_link_above_the_root_from_the_start_is_not_written_through() {
        let tree = Tree::new();
        std::fs::rename(
            tree.dir.path().join("outer"),
            tree.dir.path().join("outer-real"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            tree.dir.path().join("outer-real"),
            tree.dir.path().join("outer"),
        )
        .unwrap();
        let written = tree.write(Hooks::default());
        assert!(matches!(written, Written::Stale(_)), "{written:?}");
        assert_eq!(
            tree.bytes("outer-real/root/skills/release/SKILL.md"),
            "old rule\n"
        );
    }

    /// Whether permission bits do not stop this process (it runs as root): the unreadable-file
    /// cases cannot be made then.
    fn is_root() -> bool {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("probe");
        std::fs::write(&file, "x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o0)).unwrap();
        std::fs::read(&file).is_ok()
    }

    const TEMP: &str = ".SKILL.md.evorch-t1.tmp";

    /// The directory moves away right after the names were exchanged, and `unreadable` (the
    /// file of that name in it) cannot be read afterwards.
    fn moved_after_the_exchange(tree: &Tree, unreadable: &'static str) -> Written {
        use std::os::unix::fs::PermissionsExt;
        tree.write(Hooks {
            after_exchange: Some(Box::new(move || {
                std::fs::rename(
                    tree.root().join("skills/release"),
                    tree.dir.path().join("moved"),
                )
                .unwrap();
                std::fs::set_permissions(
                    tree.dir.path().join("moved").join(unreadable),
                    std::fs::Permissions::from_mode(0o0),
                )
                .unwrap();
            })),
            ..Hooks::default()
        })
    }

    #[test]
    fn a_directory_moved_after_the_exchange_whose_old_file_cannot_be_read_is_unresolved() {
        if is_root() {
            return;
        }
        let tree = Tree::new();
        let written = moved_after_the_exchange(&tree, TEMP);
        assert!(matches!(written, Written::Unresolved(_)), "{written:?}");
        assert_ne!(written, Written::Done);
        // The exchange was undone anyway: the name holds the old file again.
        assert_eq!(
            std::fs::metadata(tree.dir.path().join("moved/SKILL.md"))
                .unwrap()
                .len(),
            "old rule\n".len() as u64
        );
        assert_eq!(
            tree.bytes("elsewhere/root/skills/release/SKILL.md"),
            "old rule\n"
        );
    }

    #[test]
    fn a_directory_moved_after_the_exchange_whose_result_cannot_be_read_is_unresolved() {
        if is_root() {
            return;
        }
        let tree = Tree::new();
        // The result is the file under the reviewed name until the exchange is undone.
        let written = moved_after_the_exchange(&tree, "SKILL.md");
        assert!(matches!(written, Written::Unresolved(_)), "{written:?}");
        assert_eq!(
            tree.bytes("elsewhere/root/skills/release/SKILL.md"),
            "old rule\n"
        );
    }

    #[test]
    fn a_directory_moved_after_the_exchange_is_undone_and_refused_when_all_can_be_read() {
        let tree = Tree::new();
        let written = tree.write(Hooks {
            after_exchange: Some(Box::new(|| {
                std::fs::rename(
                    tree.root().join("skills/release"),
                    tree.dir.path().join("moved"),
                )
                .unwrap();
            })),
            ..Hooks::default()
        });
        assert!(matches!(written, Written::Stale(_)), "{written:?}");
        assert_eq!(tree.bytes("moved/SKILL.md"), "old rule\n");
        assert_eq!(tree.files_in("moved"), 1);
    }
}

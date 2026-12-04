//! Writes a confirmed edit into one file without ever replacing bytes it did not read.
//!
//! The file is reached from the directory descriptor of its allowed root, one path element
//! at a time and never through a link, so a directory swapped for a link on the way cannot
//! lead the write elsewhere. Every check and the write itself go through the descriptor of
//! the file's own directory. The result is built beside the file, and the two names are
//! exchanged in one step; the file that was there is then read once more, so an edit saved by
//! someone else after the last check is put back rather than lost. Where names cannot be
//! exchanged in one step nothing is written. Whatever the host cannot prove to be its own
//! temporary result is kept under the temporary name, never removed.
use std::cell::Cell;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Component, Path};

use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RenameFlags, fchmod, fstat, fsync, openat, renameat_with,
    unlinkat,
};
use storage::file_proposals::{FileEditRange, apply_edits, content_hash};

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
    Kept(String),
}

struct Seen {
    bytes: Vec<u8>,
    device: u64,
    inode: u64,
    mode: u32,
}

/// Steps through the directories of `relative` from `anchor`, none of them a link, and
/// returns the descriptor of the last one with the name of the file in it. `None` when
/// anything on the way is not a plain directory or the path leaves the anchor.
fn open_parent<'a>(anchor: &Path, relative: &'a Path) -> io::Result<Option<(OwnedFd, &'a str)>> {
    let mut names = Vec::new();
    for part in relative.components() {
        match part {
            Component::Normal(name) => match name.to_str() {
                Some(name) => names.push(name),
                None => return Ok(None),
            },
            _ => return Ok(None),
        }
    }
    let Some((file, directories)) = names.split_last() else {
        return Ok(None);
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = rustix::fs::open(anchor, flags, Mode::empty()).map_err(io::Error::from)?;
    for name in directories {
        dir = match openat(&dir, *name, flags, Mode::empty()) {
            Ok(next) => next,
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
    }
    Ok(Some((dir, file)))
}

/// The bytes of the regular file `name` of `dir`. `Ok(None)` when it is missing or is anything
/// but a regular file (a link included).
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
    Ok(read_regular(&dir, name)?.map(|seen| content_hash(&seen.bytes)))
}

/// The text of the file `relative` of `anchor`, or `None` when it is not a readable UTF-8
/// regular file.
pub(super) fn read_text(anchor: &Path, relative: &Path) -> io::Result<Option<String>> {
    let Some((dir, name)) = open_parent(anchor, relative)? else {
        return Ok(None);
    };
    Ok(read_regular(&dir, name)?.and_then(|seen| String::from_utf8(seen.bytes).ok()))
}

/// The points of a write a test uses to act in the windows between its steps.
#[derive(Default)]
pub(super) struct Hooks<'a> {
    /// After the result is built, before the last look at the file.
    pub before_check: Option<Box<dyn FnOnce() + 'a>>,
    /// After the last look, before the names are exchanged.
    pub after_check: Option<Box<dyn FnOnce() + 'a>>,
    /// After the names were exchanged, before the previous file is inspected.
    pub after_exchange: Option<Box<dyn FnOnce() + 'a>>,
}

type Exchange<'a> = &'a dyn Fn(&OwnedFd, &str, &str) -> rustix::io::Result<()>;

#[cfg(target_os = "linux")]
fn exchange_names(dir: &OwnedFd, one: &str, other: &str) -> rustix::io::Result<()> {
    renameat_with(dir, one, dir, other, RenameFlags::EXCHANGE)
}

#[cfg(not(target_os = "linux"))]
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
    exchange: Exchange<'_>,
) -> io::Result<Written> {
    let Some((dir, name)) = open_parent(anchor, relative)? else {
        return Ok(Written::Stale(
            "the file is no longer where it was reviewed",
        ));
    };
    let Some(first) = read_regular(&dir, name)? else {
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
        match read_regular(&dir, name)? {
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
        switch(
            &dir,
            &temp,
            name,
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
    if matches!(outcome, Ok(Written::Done)) {
        let _ = fsync(&dir);
    }
    outcome
}

/// Exchanges the result with the file and inspects what was there. The temporary name is
/// removed only when it is shown to hold the original or our own result.
fn switch(
    dir: &OwnedFd,
    temp: &str,
    name: &str,
    (base_hash, after_hash): (&str, &str),
    exchange: Exchange<'_>,
    exchanged: &Cell<bool>,
    after_exchange: Option<Box<dyn FnOnce() + '_>>,
) -> io::Result<Written> {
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
    // The name now holds the result and the temporary name the file that was there.
    let previous = read_regular(dir, temp)?;
    if previous
        .as_ref()
        .is_some_and(|previous| content_hash(&previous.bytes) == base_hash)
    {
        unlinkat(dir, temp, AtFlags::empty())?;
        return Ok(Written::Done);
    }
    // Someone saved in the last instant: give their file its name back.
    if exchange(dir, temp, name).is_err() {
        return Ok(Written::Kept(temp.to_owned()));
    }
    match read_regular(dir, temp)? {
        Some(ours) if content_hash(&ours.bytes) == after_hash => {
            unlinkat(dir, temp, AtFlags::empty())?;
            Ok(Written::Stale(
                "the file changed while it was being written; the newer edit is kept",
            ))
        }
        _ => {
            // The name held another newer file, now under the temporary name: swap again so
            // the newest file has its name, and keep the one it displaced beside it.
            let _ = exchange(dir, temp, name);
            Ok(Written::Kept(temp.to_owned()))
        }
    }
}

#[cfg(test)]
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

    #[test]
    fn a_directory_replaced_while_writing_leaves_the_other_place_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let (inside, elsewhere) = (dir.path().join("root"), dir.path().join("elsewhere"));
        std::fs::create_dir_all(inside.join("skills/release")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(inside.join("skills/release/SKILL.md"), "old rule\n").unwrap();
        std::fs::write(elsewhere.join("SKILL.md"), "old rule\n").unwrap();
        let edits = vec![edit("old rule", "new rule")];
        let (base, after) = (content_hash(b"old rule\n"), content_hash(b"new rule\n"));
        let written = write_exact(
            &inside,
            Path::new("skills/release/SKILL.md"),
            "t1",
            &base,
            &after,
            &edits,
            Hooks {
                before_check: Some(Box::new(|| {
                    // The directory is moved away and a link to another place takes its name.
                    std::fs::rename(inside.join("skills/release"), dir.path().join("moved"))
                        .unwrap();
                    std::os::unix::fs::symlink(&elsewhere, inside.join("skills/release")).unwrap();
                })),
                ..Hooks::default()
            },
        )
        .unwrap();
        assert_eq!(written, Written::Done);
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("SKILL.md")).unwrap(),
            "old rule\n",
            "the file the link leads to is not written"
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("moved/SKILL.md")).unwrap(),
            "new rule\n",
            "the reviewed file itself, wherever its directory went"
        );
    }
}

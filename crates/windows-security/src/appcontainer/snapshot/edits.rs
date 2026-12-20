//! A shell may edit private copies or one reserved output. Only the
//! launch owner can commit verified bytes to the original project.
use super::{Object, names};
use crate::{denied, file_times, identity, relative};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, Metadata},
    io::{self, Read},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    time::SystemTime,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};

const MAX_FILE: u64 = 4 << 20;
const MAX_TOTAL: u64 = 64 << 20;
const MAX_FILES: usize = 4096;
const MAX_CHANGED: usize = 8;

pub(in crate::appcontainer) struct Manifest {
    root: PathBuf,
    id: Object,
    files: Vec<Entry>,
    create: Option<Creation>,
    total: u64,
}

struct Entry {
    path: PathBuf,
    source: (Object, Object),
    copy: (Object, Object),
    length: u64,
    modified: SystemTime,
    changed: (i64, i64),
    digest: [u8; 32],
}

struct Creation {
    path: PathBuf,
    parent: Object,
    copy: (Object, Object),
}

enum Changes {
    Existing(Vec<Change>),
    New(Creation, Vec<u8>),
}

/// Names and identities come from the
/// trusted importer. The caller cannot substitute another destination.
pub struct PendingEdit {
    root: PathBuf,
    id: Object,
    changes: Changes,
}

struct Change {
    original: Entry,
    replacement: Vec<u8>,
}

pub(super) fn visible(meta: &Metadata) -> bool {
    meta.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) == 0
}

fn check_parents(ancestors: &[File], root: Object) -> io::Result<()> {
    let mut project = false;
    for dir in ancestors {
        project |= identity(dir)? == root;
        if project && !visible(&dir.metadata()?) {
            return Err(changed());
        }
    }
    if !project {
        return Err(changed());
    }
    Ok(())
}

fn editable(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    path.extension().is_some_and(|ext| {
        [
            "txt", "md", "csv", "tsv", "rs", "c", "h", "cpp", "hpp", "go",
        ]
        .iter()
        .any(|e| ext.eq_ignore_ascii_case(e))
    }) && !path
        .iter()
        .any(|part| part.to_string_lossy().starts_with('.'))
        && ![
            "AGENTS.md",
            "CLAUDE.md",
            "SKILL.md",
            "CMakeLists.txt",
            "requirements.txt",
            "constraints.txt",
            "build.rs",
            "go.mod",
            "go.sum",
            "Cargo.toml",
            "Cargo.lock",
        ]
        .iter()
        .any(|protected| {
            if name.is_ascii() {
                name.eq_ignore_ascii_case(protected)
            } else {
                crate::overlap(Path::new(name), Path::new(protected)).unwrap_or(true)
            }
        })
}

fn changed() -> io::Error {
    io::Error::other("project file changed during the isolated command, no edits applied")
}

fn pair((dir, file): (&File, &File)) -> io::Result<(Object, Object)> {
    Ok((identity(dir)?, identity(file)?))
}

fn read(file: &File) -> io::Result<Vec<u8>> {
    let meta = file.metadata()?;
    let len = meta.len();
    if len > MAX_FILE || !meta.is_file() {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut bytes = vec![0; len as usize];
    file.take(len).read_exact(&mut bytes)?;
    Ok(bytes)
}

impl Manifest {
    pub(super) fn new(root: &Path, id: Object) -> Self {
        Self {
            root: root.to_owned(),
            id,
            files: Vec::new(),
            create: None,
            total: 0,
        }
    }

    pub(super) fn eligible(&self, path: &Path, meta: &Metadata) -> bool {
        self.files.len() + usize::from(self.create.is_some()) < MAX_FILES
            && meta.len() <= MAX_FILE
            && self.total + meta.len() <= MAX_TOTAL
            && !meta.permissions().readonly()
            && visible(meta)
            && editable(path)
    }

    // No permission to create directory entries is granted to the package.
    // Only the host can reserve the exact name in the private snapshot.
    pub(super) fn reserve(
        &mut self,
        path: &Path,
        source: &File,
        destination: &File,
        writable: &relative::StagedObjects<'_>,
    ) -> io::Result<bool> {
        let name = Path::new(path.file_name().ok_or_else(denied)?);
        if !editable(path) || !relative::absent(source, name)? {
            return Ok(false);
        }
        if self.create.is_some() || self.files.len() >= MAX_FILES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let file = writable.create(destination, name, false)?;
        self.create = Some(Creation {
            path: path.to_owned(),
            parent: identity(source)?,
            copy: pair((destination, &file))?,
        });
        Ok(true)
    }

    pub(super) fn record(
        &mut self,
        path: PathBuf,
        source: (&File, &File),
        copy: (&File, &File),
        digest: [u8; 32],
    ) -> io::Result<()> {
        let meta = source.1.metadata()?;
        self.total += meta.len();
        self.files.push(Entry {
            path,
            source: pair(source)?,
            copy: pair(copy)?,
            length: meta.len(),
            modified: meta.modified()?,
            changed: file_times(source.1)?.changed,
            digest,
        });
        Ok(())
    }

    pub(in crate::appcontainer) fn collect(
        self,
        snapshot: &File,
    ) -> io::Result<Option<PendingEdit>> {
        let mut changes = Vec::new();
        let mut remaining = MAX_TOTAL + MAX_FILE * MAX_CHANGED as u64;
        for entry in self.files {
            let dir = relative::open_directory(snapshot, entry.path.parent().ok_or_else(denied)?)?;
            let file = relative::open_source(&dir, entry.name()?)?;
            if pair((&dir, &file))? != entry.copy {
                return Err(denied());
            }
            remaining = remaining
                .checked_sub(file.metadata()?.len())
                .ok_or(io::ErrorKind::FileTooLarge)?;
            let data = read(&file)?;
            if entry.matches(&data) {
                continue;
            }
            if changes.len() == MAX_CHANGED {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "an isolated command changed more than eight project files, no edits applied",
                ));
            }
            changes.push(Change {
                original: entry,
                replacement: data,
            });
        }
        if let Some(output) = self.create {
            if !changes.is_empty() {
                return Err(denied());
            }
            let name = Path::new(output.path.file_name().ok_or_else(denied)?);
            let dir = relative::open_directory(snapshot, output.path.parent().ok_or_else(denied)?)?;
            let file = relative::open_source(&dir, name)?;
            if pair((&dir, &file))? != output.copy {
                return Err(denied());
            }
            let bytes = read(&file)?;
            if bytes.is_empty() || self.total + bytes.len() as u64 > MAX_TOTAL {
                return Err(denied());
            }
            return Ok(Some(PendingEdit {
                root: self.root,
                id: self.id,
                changes: Changes::New(output, bytes),
            }));
        }
        if changes.is_empty() {
            return Ok(None);
        }
        changes.sort_unstable_by_key(|item| item.original.source.1);
        if changes
            .windows(2)
            .any(|pair| pair[0].original.source.1 == pair[1].original.source.1)
        {
            return Err(denied());
        }
        Ok(Some(PendingEdit {
            root: self.root,
            id: self.id,
            changes: Changes::Existing(changes),
        }))
    }
}

impl Entry {
    fn name(&self) -> io::Result<&Path> {
        Ok(Path::new(self.path.file_name().ok_or_else(denied)?))
    }

    fn matches(&self, bytes: &[u8]) -> bool {
        self.length == bytes.len() as u64 && self.digest == <[u8; 32]>::from(Sha256::digest(bytes))
    }

    fn validate(&self, file: &File) -> io::Result<()> {
        relative::require_unnamed_stream(file)?;
        let meta = file.metadata()?;
        if identity(file)? != self.source.1
            || !visible(&meta)
            || meta.permissions().readonly()
            || meta.modified()? != self.modified
            || file_times(file)?.changed != self.changed
        {
            return Err(changed());
        }
        Ok(())
    }
}

impl PendingEdit {
    pub fn relative_paths(&self) -> impl ExactSizeIterator<Item = &Path> {
        let paths: Vec<_> = match &self.changes {
            Changes::Existing(items) => items
                .iter()
                .map(|item| item.original.path.as_path())
                .collect(),
            Changes::New(output, _) => vec![output.path.as_path()],
        };
        paths.into_iter()
    }

    #[cfg(test)]
    pub fn commit(self, gate: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        self.commit_with(|| Ok(()), gate)
    }

    /// One blocking owner holds the whole set through publication. Only
    /// the final gate can authorize committing any of these changes.
    pub fn commit_with(
        self,
        mut check: impl FnMut() -> io::Result<()>,
        gate: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if identity(&relative::open_root(&self.root)?)? != self.id {
            return Err(changed());
        }
        let changes = match &self.changes {
            Changes::Existing(changes) => changes,
            Changes::New(output, bytes) => {
                check()?;
                let path = self.root.join(&output.path);
                let pins = relative::pin_parents(&path)?;
                let parent = pins.last().ok_or_else(denied)?;
                let validate = || {
                    check_parents(&pins, self.id)?;
                    if identity(parent)? != output.parent || !editable(&output.path) {
                        return Err(changed());
                    }
                    Ok(())
                };
                validate()?;
                let result = relative::create_guarded(&path, parent, bytes, || {
                    validate()?;
                    check()?;
                    gate()
                })?;
                return outcome(result);
            }
        };
        let mut pins = Vec::with_capacity(changes.len());
        let mut checked = std::collections::BTreeSet::new();
        for change in changes {
            check()?;
            let entry = &change.original;
            let path = self.root.join(&entry.path);
            let ancestors = relative::pin_parents(&path)?;
            check_parents(&ancestors, self.id)?;
            let parent = ancestors.last().ok_or_else(denied)?;
            if identity(parent)? != entry.source.0 || !editable(&entry.path) {
                return Err(changed());
            }
            // Require exact long names, once per distinct directory.
            if checked.insert(entry.source.0) {
                let listing = names(parent, super::Limits::default().entries, &mut check)?;
                for sibling in changes
                    .iter()
                    .filter(|s| s.original.source.0 == entry.source.0)
                {
                    let name = sibling.original.name()?.as_os_str();
                    if listing
                        .binary_search_by(|item| item.as_os_str().cmp(name))
                        .is_err()
                    {
                        return Err(changed());
                    }
                }
            }
            let file = relative::open_source(parent, entry.name()?)?;
            entry.validate(&file)?;
            let expected = read(&file)?;
            if !entry.matches(&expected) {
                return Err(changed());
            }
            pins.push((path, ancestors, expected));
        }
        let updates = pins
            .iter()
            .zip(changes)
            .map(|((path, ancestors, expected), change)| {
                Ok(relative::Replacement {
                    path,
                    parent: ancestors.last().ok_or_else(denied)?,
                    id: change.original.source.1,
                    expected,
                    replacement: &change.replacement,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut committing = false;
        let result = relative::replace_guarded(
            &updates,
            |index, file| changes[index].original.validate(file),
            check,
            || {
                for (_, ancestors, _) in &pins {
                    check_parents(ancestors, self.id)?;
                }
                gate()?;
                committing = true;
                Ok(())
            },
        );
        match result {
            Ok(update) => outcome(update),
            Err(error) if committing => reconcile(&updates, error, read),
            Err(error) => Err(error),
        }
    }
}

fn outcome(update: relative::Update) -> io::Result<()> {
    match update {
        relative::Update::Committed => Ok(()),
        relative::Update::Changed => Err(changed()),
        relative::Update::Unsupported => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "project edits require Transactional NTFS, no edits applied",
        )),
    }
}

// A failed commit can have taken effect. Inspect the pinned destinations
// once without another write. Only an unambiguous whole-set result counts.
fn reconcile(
    updates: &[relative::Replacement<'_>],
    error: io::Error,
    mut contents: impl FnMut(&File) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    // Retain every read pin so all observed versions coexist through
    // the decision, even when another writer races a later file.
    let mut held = Vec::with_capacity(updates.len());
    let mut original = true;
    let mut replaced = true;
    for update in updates {
        let current = (|| {
            let name = Path::new(update.path.file_name().ok_or_else(denied)?);
            let file = relative::open_source(update.parent, name)?;
            if identity(&file)? != update.id {
                return Err(changed());
            }
            let data = contents(&file)?;
            held.push(file);
            Ok(data)
        })();
        original &= current.as_deref().is_ok_and(|data| data == update.expected);
        replaced &= current
            .as_deref()
            .is_ok_and(|data| data == update.replacement);
    }
    if replaced {
        Ok(())
    } else if original {
        Err(error)
    } else {
        Err(io::Error::other(format!(
            "project edit outcome unknown after commit failure ({error}), inspect all affected files before continuing"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn reconciliation_holds_all_files_and_reports_mixed_or_unreadable_results() {
        let dir = tempfile::tempdir().unwrap();
        let parent = relative::open_root(dir.path()).unwrap();
        let paths = [dir.path().join("one.rs"), dir.path().join("two.h")];
        let updates = paths.each_ref().map(|path| {
            fs::write(path, "after").unwrap();
            relative::Replacement {
                path,
                parent: &parent,
                id: identity(&File::open(path).unwrap()).unwrap(),
                expected: b"before",
                replacement: b"after",
            }
        });
        let failure = || io::Error::other("commit failed");
        let mut seen = 0;
        reconcile(&updates, failure(), |file| {
            seen += 1;
            if seen == 2 {
                assert!(fs::write(&paths[0], "concurrent").is_err());
                assert!(fs::rename(&paths[0], dir.path().join("moved")).is_err());
            }
            read(file)
        })
        .unwrap();
        assert_eq!(seen, 2);
        fs::write(&paths[0], "before").unwrap();
        let result = || {
            reconcile(&updates, failure(), read)
                .unwrap_err()
                .to_string()
        };
        assert!(result().contains("outcome unknown"));
        fs::write(&paths[1], "before").unwrap();
        assert_eq!(result(), "commit failed");
        fs::remove_file(&paths[1]).unwrap();
        assert!(result().contains("outcome unknown"));
    }
}

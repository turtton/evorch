//! A shell may edit existing data copies. The host never grants a package
//! access to the originals. Only the launch owner can commit a verified edit.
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

pub(in crate::appcontainer) struct Manifest {
    root: PathBuf,
    id: Object,
    files: Vec<Entry>,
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

/// A single edit to an existing file. Names and identities come from the
/// trusted importer. The caller cannot substitute another destination.
pub struct PendingEdit {
    root: PathBuf,
    id: Object,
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

fn data_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    path.extension().is_some_and(|ext| {
        ["txt", "md", "csv", "tsv"]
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
        ]
        .iter()
        .any(|protected| name.eq_ignore_ascii_case(protected))
}

fn changed() -> io::Error {
    io::Error::other("project file changed during the isolated command, no edits applied")
}

fn pair((dir, file): (&File, &File)) -> io::Result<(Object, Object)> {
    Ok((identity(dir)?, identity(file)?))
}

fn read(file: File) -> io::Result<Vec<u8>> {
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
            total: 0,
        }
    }

    pub(super) fn eligible(&self, path: &Path, meta: &Metadata) -> bool {
        self.files.len() < MAX_FILES
            && meta.len() <= MAX_FILE
            && self.total + meta.len() <= MAX_TOTAL
            && !meta.permissions().readonly()
            && visible(meta)
            && data_file(path)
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
        let mut pending = None;
        let mut remaining = MAX_TOTAL + MAX_FILE;
        for entry in self.files {
            let dir = relative::open_directory(snapshot, entry.path.parent().ok_or_else(denied)?)?;
            let file = relative::open_source(&dir, entry.name()?)?;
            if pair((&dir, &file))? != entry.copy {
                return Err(denied());
            }
            remaining = remaining
                .checked_sub(file.metadata()?.len())
                .ok_or(io::ErrorKind::FileTooLarge)?;
            let data = read(file)?;
            if entry.matches(&data) {
                continue;
            }
            if pending.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "an isolated command changed multiple project files, no edits applied",
                ));
            }
            pending = Some(PendingEdit {
                root: self.root.clone(),
                id: self.id,
                original: entry,
                replacement: data,
            });
        }
        Ok(pending)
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
    pub fn relative_path(&self) -> &Path {
        &self.original.path
    }

    /// Call once on the blocking owner. The gate runs after exclusive
    /// transaction validation, immediately before commit. On an uncertain
    /// return, inspect the pinned destination once and never retry.
    pub fn commit(self, gate: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let path = self.root.join(self.relative_path());
        let pins = relative::pin_parents(&path)?;
        let parent = pins.last().ok_or_else(denied)?;
        check_parents(&pins, self.id)?;
        let entry = &self.original;
        let name = entry.name()?;
        if identity(&relative::open_root(&self.root)?)? != self.id
            || identity(parent)? != entry.source.0
            || !names(parent, super::Limits::default().entries, &mut || Ok(()))?
                .iter()
                .any(|item| item == name.as_os_str())
        {
            return Err(changed());
        }
        let file = relative::open_source(parent, name)?;
        entry.validate(&file)?;
        let expected = read(file)?;
        if !entry.matches(&expected) {
            return Err(changed());
        }
        let mut committing = false;
        let result = relative::replace_guarded(
            &path,
            parent,
            entry.source.1,
            &expected,
            &self.replacement,
            |file| entry.validate(file),
            || {
                check_parents(&pins, self.id)?;
                gate()?;
                committing = true;
                Ok(())
            },
        );
        match result {
            Ok(relative::Update::Committed) => Ok(()),
            Ok(relative::Update::Changed) => Err(changed()),
            Ok(relative::Update::Unsupported) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "project edits require Transactional NTFS, no edits applied",
            )),
            Err(error) if committing => {
                let current = relative::open_source(parent, name).and_then(|file| {
                    if identity(&file)? != entry.source.1 {
                        return Err(changed());
                    }
                    read(file)
                });
                match current {
                    Ok(data) if data == self.replacement => Ok(()),
                    Ok(data) if data == expected => Err(error),
                    _ => Err(io::Error::other(format!(
                        "project edit outcome unknown after commit failure ({error}), inspect the file before continuing"
                    ))),
                }
            }
            Err(error) => Err(error),
        }
    }
}

//! Durable record files. Keep the directory and selected object pinned
//! through each operation. Never acquire ownership by repairing an ACL.

use super::projection::{self, Directories, Files};
use super::*;
use crate::benchmark::{Baseline, spec::valid_trial};
use std::fs::File;
use windows_security::relative::Removal;

pub(in crate::benchmark) fn directory(path: &Path) -> BenchmarkResult<Directory> {
    let path = absolute(path, &std::env::current_dir()?)?;
    let pinned = Directory::pin(&path)?;
    relative::verify_private_directory(pinned.handle())?;
    relative::require_unnamed_stream(pinned.handle())?;
    Ok(pinned)
}

fn file(path: &Path) -> BenchmarkResult<(Directory, Option<File>)> {
    let parent = directory(
        path.parent()
            .ok_or_else(|| invalid("missing record parent"))?,
    )?;
    let name = Path::new(
        path.file_name()
            .ok_or_else(|| invalid("missing record file"))?,
    );
    let file = match relative::open_source(parent.handle(), name) {
        Ok(file) => {
            windows_security::validate_private_file(&file)?;
            Some(file)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    Ok((parent, file))
}

pub(in crate::benchmark) fn present(path: &Path) -> BenchmarkResult<bool> {
    Ok(file(path)?.1.is_some())
}

pub(in crate::benchmark) fn read(path: &Path, remaining: &mut u64) -> BenchmarkResult<Vec<u8>> {
    let (_parent, file) = file(path)?;
    let mut file = file.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let size = file.metadata()?.len();
    *remaining = remaining
        .checked_sub(size)
        .ok_or_else(|| invalid("benchmark record metadata exceeds the read limit"))?;
    let mut bytes = vec![0; size.try_into()?];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

// The inventory includes binary fixtures. Bound the serialized form
// before allocating it, including the expansion of JSON byte arrays.
pub(in crate::benchmark) fn write_json(
    path: &Path,
    value: &impl serde::Serialize,
) -> BenchmarkResult<()> {
    struct Buffer(Vec<u8>);
    impl io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.0.len().saturating_add(bytes.len()) as u64 > SnapshotLimits::default().bytes {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut buffer = Buffer(Vec::new());
    serde_json::to_writer(&mut buffer, value)?;
    publish(path, &buffer.0)
}

pub(in crate::benchmark) fn publish(path: &Path, bytes: &[u8]) -> BenchmarkResult<()> {
    if bytes.len() as u64 > SnapshotLimits::default().bytes {
        return Err(invalid("benchmark record metadata exceeds the write limit"));
    }
    let (parent, existing) = file(path)?;
    // The atomic publisher checks ownership again. Do not block its rename
    // by holding our non-delete-sharing validation handle.
    drop(existing);
    let name = Path::new(
        path.file_name()
            .ok_or_else(|| invalid("missing record file"))?,
    );
    windows_security::replace_private_if(parent.path(), name, bytes, || true)?;
    Ok(())
}

pub(in crate::benchmark) fn lock(root: &Path) -> BenchmarkResult<Removal> {
    let pin = directory(root)?;
    Ok(Removal::create_lock(
        pin.handle(),
        Path::new("active.lock"),
    )?)
}

pub(in crate::benchmark) fn trial(root: &Path, name: &str) -> BenchmarkResult<Directory> {
    if !valid_trial(name) {
        return Err(invalid("invalid trial name"));
    }
    let root = directory(root)?;
    let path = root.path().join("trials");
    windows_security::ensure_private(&path)?;
    let trials = directory(&path)?;
    let path = trials.path().join(name);
    windows_security::create_private(&path)?;
    directory(&path)
}

pub(in crate::benchmark) fn trial_paths(root: &Path) -> BenchmarkResult<Vec<PathBuf>> {
    let path = root.join("trials");
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
        Ok(_) => (),
    }
    let trials = directory(&path)?;
    let limit = SnapshotLimits::default().entries;
    let names =
        relative::enumerate_from_start(&relative::enumeration_cursor(trials.handle())?, limit + 1)?;
    if names.len() > limit {
        return Err(invalid("benchmark report exceeds the trial count limit"));
    }
    let mut paths = Vec::with_capacity(names.len());
    for name in names {
        if !name.to_str().is_some_and(valid_trial) {
            return Err(invalid("invalid trial directory"));
        }
        let path = trials.path().join(name);
        directory(&path)?;
        paths.push(path);
    }
    Ok(paths)
}

/// The canonical record path is part of the shared checkpoint contract.
/// On NTFS a directory at that path can be replaced between invocations.
/// Record local object identities without changing the common JSON schema.
#[derive(serde::Serialize, serde::Deserialize)]
struct Binding {
    roots: [(u64, u64); 3],
    directories: Directories,
    verifier: Verifier,
}

pub(in crate::benchmark) struct BoundDirectories {
    snapshots: Directory,
    workspace: Directory,
    verifier: Directory,
    pub(in crate::benchmark) directories: Directories,
}

impl BoundDirectories {
    fn open(
        root: &Path,
        spec: &TaskSpec,
        original: &Files,
        protected: &Files,
        expected: Option<&Binding>,
    ) -> BenchmarkResult<Self> {
        let mut paths = Self {
            snapshots: directory(&root.join("snapshots"))?,
            workspace: directory(&root.join("workspace"))?,
            verifier: directory(&root.join("verifier-fixture"))?,
            directories: Directories::new(),
        };
        if let Some(expected) = expected
            && expected.roots != paths.identities()?
        {
            return Err(invalid("benchmark directory replaced since recording"));
        }
        // Only the checked, original fixture supplies trusted names.
        let (pristine, directories) = super::tree::pristine_inventory(paths.verifier.path())?;
        if &pristine != original
            || protected.len() != spec.verifier.protected_paths.len()
            || spec.verifier.protected_paths.iter().any(|path| {
                !protected
                    .get(path)
                    .is_some_and(|bytes| pristine.get(path) == Some(bytes))
            })
        {
            return Err(invalid(
                "benchmark verifier fixture or protected set changed",
            ));
        }
        drop(pristine);
        projection::preflight(spec, original, protected, &directories)?;
        paths.directories = directories;
        Ok(paths)
    }

    fn identities(&self) -> BenchmarkResult<[(u64, u64); 3]> {
        Ok([
            windows_security::identity(self.workspace.handle())?,
            windows_security::identity(self.snapshots.handle())?,
            windows_security::identity(self.verifier.handle())?,
        ])
    }

    pub(in crate::benchmark) fn record(
        root: &Path,
        spec: &TaskSpec,
        original: &Files,
        protected: &Files,
    ) -> BenchmarkResult<Self> {
        let paths = Self::open(root, spec, original, protected, None)?;
        crate::benchmark::storage::write_json(
            &root.join("windows-directories.json"),
            &Binding {
                roots: paths.identities()?,
                directories: paths.directories.clone(),
                verifier: spec.verifier.clone(),
            },
        )?;
        Ok(paths)
    }

    fn reopen(root: &Path, baseline: &Baseline) -> BenchmarkResult<Self> {
        let expected: Binding = crate::benchmark::storage::MetadataReader::new()
            .json(&root.join("windows-directories.json"))?;
        if expected.verifier != baseline.spec.verifier {
            return Err(invalid(
                "benchmark verifier definition changed since recording",
            ));
        }
        let paths = Self::open(
            root,
            &baseline.spec,
            &baseline.original_files,
            &baseline.protected,
            Some(&expected),
        )?;
        if paths.directories != expected.directories {
            return Err(invalid("benchmark directory replaced since recording"));
        }
        Ok(paths)
    }
}

pub(in crate::benchmark) struct Replay {
    pub host: HostPaths,
    pub(in crate::benchmark) bound: BoundDirectories,
}

impl Replay {
    pub(in crate::benchmark) fn prepare(
        root: &Path,
        baseline: &Baseline,
        user: Option<&Path>,
        cache: Option<&Path>,
    ) -> BenchmarkResult<Self> {
        let mut host = HostPaths::resolve(user.or(baseline.user_config_dir.as_deref()), cache)?;
        host.check(root)?;
        host.check_location(&Location::resolve(root)?)?;
        let pins = BoundDirectories::reopen(root, baseline)?;
        if pins.workspace.path().as_os_str() != baseline.workspace.as_os_str() {
            return Err(invalid("benchmark workspace identity mismatch"));
        }
        host.bind()?;
        Ok(Self { host, bound: pins })
    }
}

/// The shared executor publishes one generated .log below this workspace.
/// Retain that exact object, once, before the temporary workspace is removed.
pub(in crate::benchmark) fn save_artifact(
    parent: &Path,
    workspace: &Path,
    source: &Path,
) -> BenchmarkResult<PathBuf> {
    use std::io::Write;

    let workspace = directory(workspace)?;
    let output = Path::new(".benchmark-tool-output");
    let name = Path::new(
        source
            .file_name()
            .ok_or_else(|| invalid("missing verifier log"))?,
    );
    if name.extension().is_none_or(|ext| ext != "log")
        || source.as_os_str() != workspace.path().join(output).join(name).as_os_str()
    {
        return Err(invalid("unexpected verifier log location"));
    }
    let logs = relative::open_source(workspace.handle(), output)?;
    let input = relative::open_source(&logs, name)?;
    let info = input.metadata()?;
    if !info.is_file() || info.len() > tools::output::CAPTURE_BYTES as u64 {
        return Err(invalid("invalid verifier log"));
    }
    let record = directory(parent)?;
    let dest = record.path().join("verifier-artifacts");
    windows_security::ensure_private(&dest)?;
    let dest = directory(&dest)?;
    let mut saved = relative::StagedFile::new(dest.handle())?;
    if io::copy(&mut input.take(info.len()), &mut saved)? != info.len() {
        return Err(invalid("verifier log changed during publication"));
    }
    saved.flush()?;
    saved.install(name, false)?;
    Ok(dest.path().join(name))
}

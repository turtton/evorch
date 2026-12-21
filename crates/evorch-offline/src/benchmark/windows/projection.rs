//! A verifier sees the original fixture and explicitly approved source
//! changes. Even directories without files are part of the trusted input.
use super::*;
use std::collections::BTreeMap;
use windows_security::appcontainer::Verifier as Program;

pub(super) type Files = BTreeMap<PathBuf, Vec<u8>>;
pub(super) type Directories = BTreeSet<PathBuf>;

/// Only data and source inputs can change. Disallow loader directories,
/// alternate executable names, manifests and package configuration even
/// when the task spec names one as an allowed artifact.
fn source_path(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    let data = matches!(
        extension.to_ascii_lowercase().as_str(),
        "txt"
            | "md"
            | "csv"
            | "tsv"
            | "rs"
            | "c"
            | "cc"
            | "cpp"
            | "cxx"
            | "h"
            | "hpp"
            | "go"
            | "zig"
            | "cs"
            | "java"
            | "kt"
            | "swift"
            | "py"
            | "rb"
            | "js"
            | "ts"
            | "jsx"
            | "tsx"
            | "html"
            | "css"
            | "sql"
    );
    data && path.iter().all(|part| {
        let part = part.to_string_lossy().to_ascii_lowercase();
        !part.starts_with('.')
            && ![".local", ".config", ".exe", ".dll", ".manifest"]
                .iter()
                .any(|suffix| part.ends_with(suffix))
    })
}

/// File contents borrow the authenticated record or the admitted changes.
/// There is no lookup through a path supplied by the candidate.
struct Projection<'a> {
    files: BTreeMap<&'a Path, &'a [u8]>,
    dirs: Directories,
}

impl<'a> Projection<'a> {
    fn new(
        spec: &'a TaskSpec,
        original: &'a Files,
        directories: &Directories,
        current: Option<&'a Files>,
    ) -> BenchmarkResult<Self> {
        let mut files: BTreeMap<_, _> = original
            .iter()
            .map(|(path, data)| (path.as_path(), data.as_slice()))
            .collect();
        let mut dirs = directories.clone();
        for path in &spec.verifier.allowed_changed_paths {
            if !source_path(path) {
                return Err(invalid(
                    "Windows benchmark outputs must be source or data files",
                ));
            }
            // At preflight reserve even optional additions. A new parent
            // cannot alias an existing directory or replace a regular file.
            let value = match current {
                Some(changes) => changes.get(path).map(Vec::as_slice),
                None => Some(original.get(path).map_or(&[][..], Vec::as_slice)),
            };
            if let Some(bytes) = value {
                files.insert(path.as_path(), bytes);
                for parent in path
                    .ancestors()
                    .skip(1)
                    .take_while(|p| !p.as_os_str().is_empty())
                {
                    dirs.insert(parent.to_owned());
                    if files.len() + dirs.len() > SnapshotLimits::default().entries {
                        return Err(invalid("too many Windows verifier inputs"));
                    }
                }
            } else {
                files.remove(path.as_path());
            }
        }
        Ok(Self { files, dirs })
    }

    fn bind(&self, spec: &TaskSpec, protected: &Files) -> BenchmarkResult<Program> {
        let entries = self
            .dirs
            .iter()
            .map(|path| (path.as_path(), None))
            .chain(self.files.iter().map(|(path, data)| (*path, Some(*data))));
        Program::bind(&spec.verifier.program, &spec.verifier.args, protected, entries)
            .map_err(|e| invalid(format!("expected a protected standalone Windows .exe with literal arguments and an exact input tree: {e}")))
    }
}

pub(super) fn preflight(
    spec: &TaskSpec,
    original: &Files,
    protected: &Files,
    dirs: &Directories,
) -> BenchmarkResult<()> {
    Projection::new(spec, original, dirs, None)?.bind(spec, protected)?;
    Ok(())
}

/// Reconstruct only the approved projection, without looking up either
/// the original fixture or the candidate a second time. The launcher
/// checks this inventory again as it copies the files into isolation.
pub(in crate::benchmark) fn materialize(
    workspace: &Path,
    spec: &TaskSpec,
    original: &Files,
    directories: &Directories,
    protected: &Files,
    current: &Files,
) -> BenchmarkResult<Program> {
    use std::io::Write;

    let view = Projection::new(spec, original, directories, Some(current))?;
    let program = view.bind(spec, protected)?;
    let _parent = Directory::pin(
        workspace
            .parent()
            .ok_or_else(|| invalid("missing verifier parent"))?,
    )?;
    windows_security::create_private(workspace)?;
    let root = private::directory(workspace)?;
    let parent = |path: &Path| {
        relative::open_directory(
            root.handle(),
            path.parent().expect("validated relative name"),
        )
    };
    // Path ordering places every parent before its descendants. Every
    // creation is exclusive, even for optional files and empty directories.
    for path in view.dirs {
        relative::create_directory(
            &parent(&path)?,
            Path::new(path.file_name().expect("directory")),
        )?;
    }
    for (path, bytes) in view.files {
        let dir = parent(path)?;
        let mut file = relative::StagedFile::new(&dir)?;
        file.write_all(bytes)?;
        file.install(Path::new(path.file_name().expect("file")), false)?;
    }
    Ok(program)
}

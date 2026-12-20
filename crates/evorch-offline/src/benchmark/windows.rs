//! Validate the original names before Win32 can normalize them. Existing
//! directories stay pinned while any path-based consumer can use them.

use super::{BenchmarkResult, TaskSpec, Verifier, invalid};
use runtime::snapshot::validate_benchmark_entry;
use std::{
    collections::BTreeSet,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};
use windows_security::{
    appcontainer::SnapshotLimits,
    installation::{self, Directory},
    overlap, relative,
};

pub(super) mod private;
pub(super) mod projection;
mod tree;
pub(super) use tree::{copy_fixture, file_inventory, reject_git_metadata};

pub(super) fn absolute(path: &Path, base: &Path) -> BenchmarkResult<PathBuf> {
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        if path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_))) {
            return Err(invalid(
                "benchmark paths require a local drive or relative name",
            ));
        }
        let mut dir = base.to_owned();
        // A relative spec may refer to a sibling. Never normalize away
        // user-supplied components that would have required a lookup.
        let mut descending = false;
        for part in path
            .to_str()
            .ok_or_else(|| invalid("invalid Windows path"))?
            .split(['/', '\\'])
        {
            match part {
                "." => continue,
                ".." if !descending && dir.pop() => continue,
                _ => relative::check_long_name(part)?,
            }
            dir.push(part);
            descending = true;
        }
        dir
    };
    installation::local_name(&path)?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            relative::check_long_name(
                name.to_str()
                    .ok_or_else(|| invalid("invalid Windows name"))?,
            )?;
        }
    }
    // Canonical Windows disk names carry a verbatim prefix. Keep that
    // spelling for comparisons even when the leaf does not exist yet.
    let raw = path
        .to_str()
        .ok_or_else(|| invalid("invalid Windows path"))?;
    if raw.starts_with(r"\\?\") {
        Ok(path)
    } else {
        Ok(PathBuf::from(format!(r"\\?\{}", raw.replace('/', r"\"))))
    }
}

pub(super) fn read_spec(path: &Path) -> BenchmarkResult<TaskSpec> {
    let path = absolute(path, &std::env::current_dir()?)?;
    let parent = Directory::pin(path.parent().ok_or_else(|| invalid("spec has no parent"))?)?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("spec needs a file name"))?;
    let file = relative::open_source(parent.handle(), Path::new(name))?;
    installation::same_name(&path, &path.canonicalize()?)?;
    if !file.metadata()?.is_file() || file.metadata()?.len() > SnapshotLimits::default().bytes {
        return Err(invalid("invalid benchmark spec file"));
    }
    let mut bytes = Vec::new();
    (&file).read_to_end(&mut bytes)?;
    let mut spec: TaskSpec = serde_json::from_slice(&bytes)?;
    let fixture = absolute(&spec.fixture_dir, parent.path())?;
    spec.fixture_dir = Directory::pin(&fixture)?.path().to_owned();
    Ok(spec)
}

pub(super) fn validate_paths(verifier: &Verifier) -> BenchmarkResult<()> {
    let mut names = BTreeSet::new();
    let limits = SnapshotLimits::default();
    for path in verifier
        .protected_paths
        .iter()
        .chain(&verifier.allowed_changed_paths)
    {
        validate_benchmark_entry(path)?;
        let key = PathBuf::from(
            path.to_str()
                .ok_or_else(|| invalid("invalid verifier path"))?
                .replace('/', r"\")
                .to_uppercase(),
        );
        if names.len() >= limits.entries
            || key.components().count() > limits.depth + 1
            || key
                .iter()
                .any(|part| part == "TARGET" || part == ".BENCHMARK-TOOL-OUTPUT")
            || !names.insert(key)
        {
            return Err(invalid("invalid or conflicting verifier path"));
        }
    }
    for path in &names {
        if path
            .ancestors()
            .skip(1)
            .any(|parent| names.contains(parent))
        {
            return Err(invalid("overlapping verifier files"));
        }
    }
    Ok(())
}

/// A validated, possibly missing suffix on one pinned local directory.
struct Location {
    anchor: Directory,
    path: PathBuf,
}

impl Location {
    fn resolve(path: &Path) -> BenchmarkResult<Self> {
        for parent in path.ancestors() {
            match Directory::pin(parent) {
                Ok(anchor) => {
                    let path = if path == parent {
                        anchor.path().to_owned()
                    } else {
                        anchor.path().join(path.strip_prefix(parent)?)
                    };
                    return Ok(Self { anchor, path });
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(invalid("benchmark requires a local NTFS directory"))
    }

    fn overlaps(&self, other: &Self) -> BenchmarkResult<bool> {
        if overlap(&self.path, &other.path)? {
            return Ok(true);
        }
        let a = self.path.strip_prefix(self.anchor.path())?;
        let b = other.path.strip_prefix(other.anchor.path())?;
        if let Some(suffix) = self.anchor.relative_directory(&other.anchor)? {
            return Ok(overlap(a, &suffix.join(b))?);
        }
        if let Some(suffix) = other.anchor.relative_directory(&self.anchor)? {
            return Ok(overlap(&suffix.join(a), b)?);
        }
        Ok(false)
    }

    fn bind(&mut self) -> BenchmarkResult<()> {
        if self.anchor.path() != self.path {
            // A sibling (including another approved directory) may have
            // created parents. Validate the full chain again before use.
            let current = Self::resolve(&self.path)?;
            if current.anchor.path() != current.path {
                let _parent = current.create_parents()?;
                windows_security::create_private(&current.path)?;
            }
            self.anchor = Directory::pin(&self.path)?;
        }
        Ok(())
    }

    fn create_parents(&self) -> BenchmarkResult<Directory> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| invalid("output has no parent"))?;
        let mut pins = vec![self.anchor.handle().try_clone()?];
        for name in parent.strip_prefix(self.anchor.path())?.iter() {
            // Every component below the pinned prefix was absent. A new
            // occupant is a conflict, never a directory to follow.
            let next = relative::create_directory(pins.last().unwrap(), Path::new(name))?;
            pins.push(next);
        }
        let directory = Directory::pin(parent)?;
        if windows_security::identity(directory.handle())?
            != windows_security::identity(pins.last().unwrap())?
        {
            return Err(invalid("benchmark output parent changed"));
        }
        Ok(directory)
    }
}

pub(super) struct HostPaths {
    user: Location,
    cache: Location,
}

impl HostPaths {
    pub(super) fn resolve(user: Option<&Path>, cache: Option<&Path>) -> BenchmarkResult<Self> {
        let cwd = std::env::current_dir()?;
        let user = user
            .map(Path::to_owned)
            .or_else(config::user_config_dir)
            .ok_or_else(|| invalid("pass --user-config for credentials"))?;
        let cache = cache
            .map(Path::to_owned)
            .unwrap_or_else(catalog::default_cache_dir);
        let user = absolute(&user, &cwd)?;
        let cache = absolute(&cache, &cwd)?;
        Ok(Self {
            user: Location::resolve(&user)?,
            cache: Location::resolve(&cache)?,
        })
    }

    pub(super) fn check(&self, path: &Path) -> BenchmarkResult<()> {
        // Includes mixed-case evorch-events.db and all its sidecars,
        // even if the database and some parent directories do not exist.
        if overlap(&self.user.path, path)? || overlap(&self.cache.path, path)? {
            return Err(invalid(
                "benchmark overlaps credentials, the settings database or the model cache",
            ));
        }
        Ok(())
    }

    fn check_location(&self, location: &Location) -> BenchmarkResult<()> {
        if self.user.overlaps(location)? || self.cache.overlaps(location)? {
            return Err(invalid("benchmark overlaps protected host directories"));
        }
        Ok(())
    }

    pub(super) fn bind(&mut self) -> BenchmarkResult<()> {
        self.user.bind()?;
        self.cache.bind()
    }

    pub(super) fn user(&self) -> PathBuf {
        self.user.path.clone()
    }

    pub(super) fn cache(&self) -> PathBuf {
        self.cache.path.clone()
    }
}

pub(super) struct RecordPaths {
    pub(super) host: HostPaths,
    pub(super) output: super::storage::Publication,
    _fixture: Directory,
}

impl RecordPaths {
    pub(super) fn prepare(
        spec_path: &Path,
        output: &Path,
        user: Option<&Path>,
        cache: Option<&Path>,
    ) -> BenchmarkResult<(TaskSpec, Self)> {
        let cwd = std::env::current_dir()?;
        let output = absolute(output, &cwd)?;
        let spec_path = absolute(spec_path, &cwd)?;
        let mut host = HostPaths::resolve(user, cache)?;
        host.check(&output)?;
        host.check(&spec_path)?;
        let spec_parent = spec_path
            .parent()
            .ok_or_else(|| invalid("spec has no parent"))?;
        let spec_parent = Directory::pin(spec_parent)?;
        let source = Location {
            path: spec_parent.path().join(
                spec_path
                    .file_name()
                    .ok_or_else(|| invalid("missing spec name"))?,
            ),
            anchor: spec_parent,
        };
        host.check_location(&source)?;
        let mut spec = TaskSpec::load(&spec_path)?;
        host.check(&spec.fixture_dir)?;
        let fixture = Location::resolve(&spec.fixture_dir)?;
        host.check_location(&fixture)?;
        if fixture.anchor.path() != fixture.path {
            return Err(invalid("missing fixture directory"));
        }
        let fixture = fixture.anchor;
        spec.fixture_dir = fixture.path().to_owned();
        let dest = Location::resolve(&output)?;
        if dest.anchor.path() == dest.path
            || overlap(fixture.path(), &dest.path)?
            || fixture.contains_directory(&dest.anchor)?
        {
            return Err(invalid(
                "benchmark output must be new and outside the fixture",
            ));
        }
        host.check_location(&dest)?;
        let _parent = dest.create_parents()?;
        windows_security::create_private(&dest.path)?;
        let output = Directory::pin(&dest.path)?;
        relative::verify_private_directory(output.handle())?;
        host.bind()?;
        Ok((
            spec,
            Self {
                host,
                output: super::storage::Publication::new(output),
                _fixture: fixture,
            },
        ))
    }
}

#[cfg(test)]
mod tests;

//! Read, copy and check trees through the same bounded walk. Use the
//! enumerated long name and never follow an entry through a second lookup.
use super::*;
use std::{collections::BTreeMap, fs::File, io::Write};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Copy,
    Inventory,
    Pristine,
    Check,
}

struct Walk {
    op: Operation,
    remaining: SnapshotLimits,
    files: BTreeMap<PathBuf, Vec<u8>>,
    directories: BTreeSet<PathBuf>,
}

impl Walk {
    fn start(root: &Path, dest: Option<&File>, op: Operation) -> BenchmarkResult<Self> {
        let source = Directory::pin(root)?;
        relative::require_unnamed_stream(source.handle())?;
        let mut walk = Self {
            op,
            remaining: SnapshotLimits::default(),
            files: BTreeMap::new(),
            directories: BTreeSet::new(),
        };
        walk.visit(source.handle(), dest, Path::new(""), 0)?;
        Ok(walk)
    }

    fn visit(
        &mut self,
        parent: &File,
        dest: Option<&File>,
        here: &Path,
        depth: usize,
    ) -> BenchmarkResult<()> {
        if depth > self.remaining.depth {
            return Err(invalid("benchmark directory too deep"));
        }
        let cursor = relative::enumeration_cursor(parent)?;
        let names = relative::enumerate_from_start(&cursor, self.remaining.entries + 1)?;
        self.remaining.entries = self
            .remaining
            .entries
            .checked_sub(names.len())
            .ok_or_else(|| invalid("too many benchmark entries"))?;
        let mut seen = BTreeSet::new();
        for name in names {
            let text = name
                .to_str()
                .ok_or_else(|| invalid("invalid benchmark name"))?;
            let key = text.to_uppercase();
            if !seen.insert(key.clone()) {
                return Err(invalid("conflicting benchmark paths"));
            }
            let path = here.join(&name);
            if self.op == Operation::Copy && matches!(text, ".git" | "target") {
                continue;
            }
            if self.op == Operation::Inventory
                && depth == 0
                && matches!(text, "target" | ".benchmark-tool-output")
            {
                continue;
            }
            if text.eq_ignore_ascii_case(".git") {
                return Err(invalid("benchmark workspace must stay .git-free"));
            }
            validate_benchmark_entry(&path)?;
            if (key == "TARGET" && text != "target")
                || (key == ".BENCHMARK-TOOL-OUTPUT"
                    && (text != ".benchmark-tool-output" || self.op == Operation::Copy))
            {
                return Err(invalid("unexpected generated directory in benchmark"));
            }
            let name = Path::new(&name);
            let mut input = relative::open_source(parent, name)?;
            let metadata = input.metadata()?;
            if metadata.is_dir() {
                if self.op == Operation::Pristine {
                    self.directories.insert(path.clone());
                }
                let child = dest
                    .map(|dir| relative::create_directory(dir, name))
                    .transpose()?;
                self.visit(&input, child.as_ref(), &path, depth + 1)?;
                continue;
            }
            if !metadata.is_file() {
                return Err(invalid("benchmark requires ordinary files"));
            }
            let size = metadata.len();
            self.remaining.bytes = self
                .remaining
                .bytes
                .checked_sub(size)
                .ok_or_else(|| invalid("benchmark exceeds snapshot byte limit"))?;
            match self.op {
                Operation::Copy => {
                    let mut output = relative::create_new(dest.expect("copy destination"), name)?;
                    if io::copy(&mut input.take(size), &mut output)? != size {
                        return Err(invalid("benchmark file changed while copying"));
                    }
                    output.flush()?;
                }
                Operation::Inventory | Operation::Pristine => {
                    let mut bytes = vec![0; size.try_into()?];
                    input.read_exact(&mut bytes)?;
                    self.files.insert(path, bytes);
                }
                Operation::Check => (),
            }
        }
        Ok(())
    }
}

pub(in crate::benchmark) fn copy_fixture(source: &Path, destination: &Path) -> BenchmarkResult<()> {
    let _parent = Directory::pin(
        destination
            .parent()
            .ok_or_else(|| invalid("fixture needs a parent"))?,
    )?;
    windows_security::create_private(destination)?;
    let dest = Directory::pin(destination)?;
    Walk::start(source, Some(dest.handle()), Operation::Copy)?;
    Ok(())
}

pub(super) fn pristine_inventory(
    workspace: &Path,
) -> BenchmarkResult<(projection::Files, projection::Directories)> {
    let tree = Walk::start(workspace, None, Operation::Pristine)?;
    Ok((tree.files, tree.directories))
}

pub(in crate::benchmark) fn file_inventory(
    workspace: &Path,
) -> BenchmarkResult<BTreeMap<PathBuf, Vec<u8>>> {
    Ok(Walk::start(workspace, None, Operation::Inventory)?.files)
}

pub(in crate::benchmark) fn reject_git_metadata(workspace: &Path) -> BenchmarkResult<()> {
    Walk::start(workspace, None, Operation::Check)?;
    Ok(())
}

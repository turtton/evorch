//! Read only explicitly staged worktree files, index and local objects.
//! No Git startup, global configuration, external drivers or hooks.
mod attributes;
mod config;
mod index;
mod measure;
mod patch;
mod repository;

use gix_hash::{Kind, ObjectId};
use gix_object::{FindExt, Kind::Blob};
use repository::{read, unsupported};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

const MAX_FILE: usize = 16 << 20;

fn blob_id(kind: Kind, data: &[u8]) -> io::Result<ObjectId> {
    gix_object::compute_hash(kind, Blob, data).map_err(|_| unsupported())
}

// Only names enumerated in this immutable snapshot may be opened. Reject
// short names and case aliases, even when the filesystem resolves them.
#[derive(Default)]
struct Directories {
    listing: HashMap<PathBuf, HashSet<OsString>>,
    rule_dirs: HashSet<PathBuf>,
}

impl Directories {
    fn worktree(&mut self, root: &Path, path: &str) -> io::Result<Option<Vec<u8>>> {
        self.locate(root, path)?
            .map(|file| read(&file, MAX_FILE as u64))
            .transpose()
    }

    // A working diff without stage 2 needs no working bytes. Still
    // reject aliases and directory/file conflicts in the worktree.
    fn conflict_present(&mut self, root: &Path, path: &str) -> io::Result<bool> {
        let Some(file) = self.locate(root, path)? else {
            return Ok(false);
        };
        if !fs::metadata(file)?.is_file() {
            return Err(unsupported());
        }
        Ok(true)
    }

    fn locate(&mut self, root: &Path, path: &str) -> io::Result<Option<PathBuf>> {
        let mut current = root.to_owned();
        for part in path.split('/') {
            let names = match self.listing.entry(current.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let names = fs::read_dir(&current)?
                        .map(|item| item.map(|f| f.file_name()))
                        .collect::<io::Result<HashSet<_>>>()?;
                    if names.iter().any(|name| {
                        name.eq_ignore_ascii_case(attributes::NAME)
                            && (name != attributes::NAME
                                || (current != root && !self.rule_dirs.contains(&current)))
                    }) {
                        return Err(unsupported());
                    }
                    e.insert(names)
                }
            };
            current.push(part);
            if !names.contains(std::ffi::OsStr::new(part)) {
                return if current.try_exists()? {
                    Err(unsupported())
                } else {
                    Ok(None)
                };
            }
        }
        Ok(Some(current))
    }
}

fn original<'a>(
    store: &gix_odb::Handle,
    id: ObjectId,
    buffer: &'a mut Vec<u8>,
) -> io::Result<&'a [u8]> {
    let object = store.find(&id, buffer).map_err(|_| unsupported())?;
    if object.kind != Blob
        || object.data.len() > MAX_FILE
        || gix_object::compute_hash(id.kind(), Blob, object.data).map_err(|_| unsupported())? != id
    {
        return Err(unsupported());
    }
    Ok(object.data)
}

fn objects(git: &Path, hash: gix_hash::Kind) -> io::Result<gix_odb::Handle> {
    gix_odb::at_opts(
        git.join("objects"),
        hash,
        None,
        gix_odb::store::init::Options {
            alloc_limit_bytes: Some(MAX_FILE * 2),
            current_dir: Some(git.to_owned()),
            use_multi_pack_index: false,
            ..Default::default()
        },
    )
}

use crate::{
    git_index::Query as IndexQuery,
    git_patch::{Output, Source},
};

fn selected(filter: Option<&str>, path: &str) -> bool {
    filter.is_none_or(|name| {
        name == "."
            || path == name
            || path
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

// An ordinary literal filter can exclude a submodule completely. This
// never authorizes a comparison inside it or changes explicit ignore mode.
fn scoped_links<'a>(
    source: Source,
    filter: Option<&'a str>,
    settings: &config::Settings,
) -> Option<&'a str> {
    if settings.partial
        || settings.worktree_config
        || !matches!(
            source,
            Source::Worktree { .. }
                | Source::Index { .. }
                | Source::Head { .. }
                | Source::Against {
                    base: crate::git_head::Revision::HEAD,
                    ..
                }
        )
    {
        return None;
    }
    filter.filter(|path| !matches!(*path, "" | "."))
}

fn check_disjoint_links(entries: &[index::Entry], filter: &str) -> io::Result<()> {
    let mut links = entries.iter().filter(|e| e.mode == 0o160000).peekable();
    if links.peek().is_none() {
        return Ok(());
    }
    for part in filter.split('/') {
        crate::relative::check_long_name(part)?;
        if part.eq_ignore_ascii_case(".git") || part.contains(['[', ']']) {
            return Err(unsupported());
        }
    }
    let filter = filter.to_uppercase();
    for link in links {
        for part in link.path.split('/') {
            crate::relative::check_long_name(part)?;
        }
        let name = link.path.to_uppercase();
        if link.stage != 0
            || link.skip_worktree
            || link.id.is_null()
            || selected(Some(&filter), &name)
            || selected(Some(&name), &filter)
        {
            return Err(unsupported());
        }
    }
    Ok(())
}

enum Query<'a> {
    Diff(Source, Option<&'a str>, Output),
    Index(IndexQuery, &'a str),
    Status(crate::git_status::Options, &'a str),
}

// Worktree bytes are cleaned relative to the index even when the
// original side of the requested patch comes from a different tree.
fn working_version<'a>(
    indexed: patch::Version<'_>,
    data: Option<&'a mut Vec<u8>>,
    digest: gix_filter::eol::AttributesDigest,
) -> io::Result<Option<patch::Version<'a>>> {
    let Some(data) = data else { return Ok(None) };
    attributes::clean(data, indexed.data, digest)?;
    let id = if data == indexed.data {
        indexed.id
    } else {
        blob_id(indexed.id.kind(), data)?
    };
    Ok(Some(patch::Version {
        id,
        mode: indexed.mode,
        data,
    }))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Coverage {
    Complete,
    OmittedTarget,
}

impl Coverage {
    // The same proof applies to both the index and the relevant HEAD tree.
    // In particular, an empty index does not make a staged deletion safe.
    fn check<'a>(self, mut names: impl Iterator<Item = &'a str>) -> io::Result<()> {
        if self == Self::OmittedTarget
            && names.any(|path| {
                path.split('/')
                    .next()
                    .is_some_and(|part| part.eq_ignore_ascii_case("target"))
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the omitted target directory contains a tracked path",
            ));
        }
        Ok(())
    }
}

// Only verified index flags identify skipped paths. A missing ordinary
// file is still a deletion. Refuse a materialized skipped file instead of
// depending on how the installed Git refreshes or expands its index.
fn check_sparse(root: &Path, entries: &[index::Entry], filter: Option<&str>) -> io::Result<()> {
    let mut dirs = Directories::default();
    // A skipped subtree can have a materialized ancestor with its own
    // tracked rules. Permit the same paths during absence checks. The
    // content query still verifies every applicable rule before use.
    attributes::inventory(root, &mut dirs, entries, attributes::Usage::Report(filter))?;
    for entry in entries {
        if entry.stage != 0 || !matches!(entry.mode, 0o100644 | 0o100755) || entry.id.is_null() {
            return Err(unsupported());
        }
        if entry.skip_worktree
            && (attributes::rule_directory(&entry.path).is_some()
                || (selected(filter, &entry.path) && dirs.locate(root, &entry.path)?.is_some()))
        {
            return Err(unsupported());
        }
    }
    Ok(())
}

#[cfg(test)]
fn query(root: &Path, operation: Query<'_>) -> io::Result<Vec<u8>> {
    query_snapshot(root, operation, Coverage::Complete)
}

fn query_snapshot(root: &Path, operation: Query<'_>, coverage: Coverage) -> io::Result<Vec<u8>> {
    if coverage == Coverage::OmittedTarget {
        match operation {
            Query::Diff(source, None, output) if !source.metadata_names(output) => (),
            Query::Status(_, cwd)
                if cwd == "."
                    || (!cwd.contains('\\')
                        && cwd
                            .split('/')
                            .all(|part| crate::relative::check_name(part).is_ok())) =>
            {
                coverage.check(std::iter::once(cwd))?;
            }
            _ => return Err(unsupported()),
        }
        if fs::read_dir(root.join("target"))?.next().is_some() {
            return Err(unsupported());
        }
    }
    let git = root.join(".git");
    let purpose = match operation {
        Query::Index(..) => config::Purpose::IndexOnly,
        Query::Status(options, _) if options.branch => config::Purpose::BranchStatus,
        Query::Diff(source, _, output) if source.metadata_names(output) => config::Purpose::Head,
        // The internal link marker is never a patch or a worktree request.
        Query::Diff(Source::IndexIgnoringSubmodules { .. }, ..) => return Err(unsupported()),
        // Do not report line counts for a custom diff algorithm or driver.
        Query::Diff(Source::Worktree { .. }, _, Output::Stats { .. }) => {
            config::Purpose::Comparison
        }
        Query::Diff(Source::Worktree { .. }, ..) => config::Purpose::Worktree,
        _ => config::Purpose::Comparison,
    };
    let settings = repository::validate(&git, purpose)?;
    if let Query::Diff(source @ Source::Commits { .. }, filter, output) = operation
        && source.metadata_names(output)
    {
        // Tree-to-tree names never depend on the checkout or its index.
        return measure::staged::run(root, &settings, &[], filter, source, coverage, output);
    }
    let scoped = match operation {
        Query::Diff(source, filter, _) => scoped_links(source, filter, &settings),
        _ => None,
    };
    let index = git.join("index");
    let entries = if index.try_exists()? {
        let bytes = read(&index, 64 << 20)?;
        match operation {
            _ if purpose.metadata_only() || settings.worktree_config => {
                index::inspect(&bytes, settings.format, settings.sparse_index)?
            }
            Query::Diff(source, _, output) if scoped.is_some() => {
                let conflicts = matches!(source, Source::Worktree { .. }) && output.names();
                index::filtered(&bytes, settings.format, conflicts)?
            }
            Query::Status(..)
            | Query::Diff(Source::Worktree { .. }, _, Output::NameOnly | Output::NameStatus) => {
                index::with_conflicts(&bytes, settings.format)?
            }
            _ => index::parse(&bytes, settings.format)?,
        }
    } else {
        Vec::new()
    };
    if let Some(path) = scoped {
        check_disjoint_links(&entries, path)?;
    }
    let mut sparse_store = None;
    let entries = if settings.sparse_index && entries.iter().any(index::Entry::sparse_directory) {
        // Git for Windows can return an empty diff for a literal path
        // inside a collapsed directory even when the directory changed.
        // Do not silently report a clean file or change path semantics.
        if let Query::Diff(source, Some(path), _) = operation
            && !matches!(source, Source::Worktree { .. })
            && entries
                .iter()
                .any(|e| e.sparse_directory() && path.starts_with(&e.path))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "select the collapsed sparse directory itself for this Git diff",
            ));
        }
        let store = objects(&git, settings.format)?;
        let logical = measure::expand_index(&store, entries)?;
        sparse_store = Some(store);
        logical
    } else {
        entries
    };
    if settings.worktree_config && !purpose.metadata_only() {
        let filter = match operation {
            Query::Diff(_, filter, _) => filter,
            Query::Status(..) => None,
            Query::Index(..) => unreachable!(),
        };
        check_sparse(root, &entries, filter)?;
    }
    coverage.check(entries.iter().map(|entry| entry.path.as_str()))?;
    let mut patch = patch::Patch::default();
    let (filter, output, no_renames) = match operation {
        Query::Diff(
            source @ (Source::Index { .. }
            | Source::IndexIgnoringSubmodules { .. }
            | Source::Head { .. }
            | Source::Against { .. }
            | Source::Commits { .. }),
            filter,
            output,
        ) => {
            return measure::staged::run(
                root, &settings, &entries, filter, source, coverage, output,
            );
        }
        Query::Status(options, cwd) => {
            return measure::status::run(root, &settings, &entries, options, cwd, coverage);
        }
        Query::Diff(Source::Worktree { .. }, ..) if entries.is_empty() => return Ok(Vec::new()),
        Query::Diff(Source::Worktree { no_renames }, path, output) => (path, output, no_renames),
        Query::Index(IndexQuery::Blob(stage), path) => {
            crate::git_head::check_blob_path(path)?;
            let position = entries
                .binary_search_by(|entry| (entry.path.as_str(), entry.stage).cmp(&(path, stage)))
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "no such path at the selected Git index stage",
                    )
                })?;
            let entry = &entries[position];
            if !matches!(entry.mode, 0o100644 | 0o100755) {
                return Err(unsupported());
            }
            let store = match sparse_store {
                Some(store) => store,
                None => objects(&git, settings.format)?,
            };
            let mut buf = Vec::new();
            return Ok(original(&store, entry.id, &mut buf)?.to_vec());
        }
        Query::Index(listing, cwd) => {
            let prefix = if cwd == "." {
                String::new()
            } else {
                format!("{cwd}/")
            };
            // The validated index is already in Git's byte order. A
            // deleted worktree file remains tracked until removed there.
            for entry in entries {
                if listing == IndexQuery::Unmerged && entry.stage == 0 {
                    continue;
                }
                if let Some(name) = entry.path.strip_prefix(&prefix) {
                    if listing != IndexQuery::Names {
                        write!(patch, "{:06o} {} {}\t", entry.mode, entry.id, entry.stage)?;
                    }
                    writeln!(patch, "{}", settings.quote(name))?;
                }
            }
            return patch.finish();
        }
    };
    let store = objects(&git, settings.format)?;
    let mut directories = Directories::default();
    let mut attributes = attributes::Attributes::load(
        root,
        &mut directories,
        &entries,
        &store,
        &settings,
        attributes::Usage::Report(filter),
    )?;
    let mut buf = Vec::new();
    let mut remaining = 512usize << 20;
    let mut deleted = false;
    let mut present_conflict = false;
    for group in entries.chunk_by(|a, b| a.path == b.path) {
        let first = &group[0];
        if first.skip_worktree || !selected(filter, &first.path) {
            continue;
        }
        let entry = if first.stage == 0 {
            first
        } else {
            // Git prints the unmerged path once, then independently
            // compares our side with the working file if our side exists.
            patch.named(&settings, output, 'U', &first.path)?;
            let Some(ours) = group.iter().find(|e| e.stage == 2) else {
                present_conflict |= directories.conflict_present(root, &first.path)?;
                continue;
            };
            ours
        };
        let original = original(&store, entry.id, &mut buf)?;
        let mut new = directories.worktree(root, &entry.path)?;
        deleted |= new.is_none();
        present_conflict |= first.stage != 0 && new.is_some();
        remaining = remaining
            .checked_sub(original.len() + new.as_ref().map_or(0, Vec::len))
            .ok_or(io::ErrorKind::FileTooLarge)?;
        let before = patch::Version {
            id: entry.id,
            mode: entry.mode,
            data: original,
        };
        let rules = attributes.for_path(&entry.path);
        let after = working_version(before, new.as_mut(), rules.eol)?;
        patch.change(
            patch::Format::Display {
                git: &git,
                store: &store,
                settings: &settings,
                output,
            },
            &entry.path,
            Some(before),
            after,
            rules.binary_diff,
        )?;
    }
    // An unmerged path with working bytes can be the destination of
    // a rename, even when it has no stage 2. Git can collapse a deletion
    // into that record (e.g. U100). Never emit an unpaired approximation.
    if !no_renames && deleted && present_conflict {
        return Err(measure::staged::ambiguous_rename());
    }
    patch.finish()
}

/// Entry point for the separately packaged, resource-limited worker.
pub fn run() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next().ok_or_else(unsupported)?;
    if first == "--measure-replay" {
        let root = PathBuf::from(args.next().ok_or_else(unsupported)?);
        let mut next = || {
            args.next()
                .and_then(|s| s.into_string().ok())
                .ok_or_else(unsupported)
        };
        let baseline = crate::measurement::Baseline::new(next()?, next()?)?;
        if !root.is_absolute() || args.next().is_some() {
            return Err(unsupported());
        }
        return io::stdout()
            .lock()
            .write_all(&measure::run(&root, baseline)?);
    }
    let head = first.to_str().and_then(crate::git_head::Query::parse);
    let blob = first
        .to_str()
        .and_then(crate::git_head::Revision::from_blob_marker);
    if head.is_some() || blob.is_some() {
        let root = PathBuf::from(args.next().ok_or_else(unsupported)?);
        let query = match head {
            Some(query) => query,
            None => {
                let path = args
                    .next()
                    .and_then(|s| s.into_string().ok())
                    .ok_or_else(unsupported)?;
                crate::git_head::check_blob_path(&path)?;
                crate::git_head::Query::Blob(blob.ok_or_else(unsupported)?, path)
            }
        };
        if !root.is_absolute() || args.next().is_some() {
            return Err(unsupported());
        }
        let output = measure::query_head(&root, query)?;
        return io::stdout().lock().write_all(&output);
    }
    // Only canonical status and unfiltered diff operations may carry the
    // internal prefix. Replay and metadata commands are parsed separately.
    let (first, coverage) = if first == crate::git_patch::OMIT_TARGET {
        (
            args.next().ok_or_else(unsupported)?,
            Coverage::OmittedTarget,
        )
    } else {
        (first, Coverage::Complete)
    };
    let output = Output::from_marker(&first);
    let first = if output == Output::Patch {
        first
    } else {
        args.next().ok_or_else(unsupported)?
    };
    let source = Source::from_marker(&first);
    let index_query = first.to_str().and_then(IndexQuery::parse);
    let status = first.to_str().and_then(crate::git_status::Options::parse);
    if output != Output::Patch && (index_query.is_some() || status.is_some()) {
        return Err(unsupported());
    }
    let root = PathBuf::from(
        if source.marker().is_some() || index_query.is_some() || status.is_some() {
            args.next().ok_or_else(unsupported)?
        } else {
            first
        },
    );
    let filter = args
        .next()
        .map(|s| s.into_string().map_err(|_| unsupported()))
        .transpose()?;
    if !root.is_absolute() || args.next().is_some() {
        return Err(unsupported());
    }
    let operation = if let Some(options) = status {
        Query::Status(options, filter.as_deref().ok_or_else(unsupported)?)
    } else if let Some(query) = index_query {
        Query::Index(query, filter.as_deref().ok_or_else(unsupported)?)
    } else {
        Query::Diff(source, filter.as_deref(), output)
    };
    let output = query_snapshot(&root, operation, coverage)?;
    io::stdout().lock().write_all(&output)
}

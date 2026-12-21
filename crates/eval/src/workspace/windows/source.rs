//! A recorded object name is the only input to the history walk. Stage
//! objects privately, never a repository's config, refs or helper programs.
use super::*;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Seek, SeekFrom},
};

pub(super) struct Source {
    pub(super) root: Directory,
    meta: Directory,
    objects: Directory,
    pub(super) format: &'static str,
}

fn names(dir: &File, limit: usize) -> io::Result<Vec<String>> {
    let mut names = relative::enumerate_from_start(
        &relative::enumeration_cursor(dir)?,
        limit.saturating_add(1),
    )?
    .into_iter()
    .map(|name| {
        name.into_string()
            .map_err(|_| invalid("non-UTF8 object name"))
    })
    .collect::<io::Result<Vec<_>>>()?;
    names.sort_unstable();
    Ok(names)
}

fn exact_file(dir: &File, name: &str) -> io::Result<File> {
    let file = relative::open_source(dir, Path::new(name))?;
    windows_security::identity(&file)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected an ordinary Git file"));
    }
    Ok(file)
}

fn read(dir: &File, name: &str) -> io::Result<Vec<u8>> {
    let file = exact_file(dir, name)?;
    let mut bytes = Vec::new();
    file.take(1_048_577).read_to_end(&mut bytes)?;
    if bytes.len() > 1_048_576 {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(bytes)
}

fn refuse(dir: &File, forbidden: &[&str]) -> io::Result<()> {
    for name in forbidden {
        match relative::open_source(dir, Path::new(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(_) => return Err(invalid("unsupported external or partial Git history")),
        }
    }
    Ok(())
}

impl Source {
    pub(super) fn open(path: &Path, head: &str) -> Result<Self, PrepareError> {
        let format = match head.len() {
            40 if oid(head, 40) => "sha1",
            64 if oid(head, 64) => "sha256",
            _ => return Err(invalid("expected a full recorded commit ID").into()),
        };
        let path = std::path::absolute(path)?;
        let root = Directory::pin(&path)
            .map_err(|e| PrepareError::NoSourceRepository(format!("{}: {e}", path.display())))?;
        let meta = Directory::pin(&root.path().join(".git"))
            .map_err(|e| PrepareError::NoSourceRepository(format!("{}: {e}", path.display())))?;
        let objects = Directory::pin(&meta.path().join("objects"))?;
        relative::require_unnamed_stream(meta.handle())?;
        relative::require_unnamed_stream(objects.handle())?;
        let source = Self {
            root,
            meta,
            objects,
            format,
        };
        source.reject_redirects()?;
        Ok(source)
    }

    fn reject_redirects(&self) -> io::Result<()> {
        refuse(
            self.meta.handle(),
            &["commondir", "gitdir", "shallow", "config.worktree"],
        )?;
        match relative::open_directory(self.objects.handle(), Path::new("info")) {
            Ok(info) => refuse(&info, &["alternates", "http-alternates"])?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    fn validate_metadata(&self, git: &Git, mirror: &Path) -> Result<(), PrepareError> {
        let head = read(self.meta.handle(), "HEAD")?;
        if !(head.starts_with(b"ref: refs/")
            || oid(
                std::str::from_utf8(&head).unwrap_or_default().trim(),
                if self.format == "sha1" { 40 } else { 64 },
            ))
        {
            return Err(invalid("invalid source HEAD").into());
        }
        let config = read(self.meta.handle(), "config")?;
        // Parse the bytes, without executing Git in the checkout or
        // resolving external include paths. Never install these settings.
        let parsed = git.input(
            mirror,
            &["config", "--file", "-", "--no-includes", "-z", "--list"],
            &config,
            None,
        )?;
        let mut format = "sha1";
        for item in parsed.split(|c| *c == 0).filter(|item| !item.is_empty()) {
            let (key, value) = match item.iter().position(|b| *b == b'\n') {
                Some(pos) => (&item[..pos], &item[pos + 1..]),
                None => (item, b"true".as_slice()),
            };
            match key {
                b"extensions.objectformat" if value == b"sha256" => format = "sha256",
                b"extensions.objectformat" if value == b"sha1" => format = "sha1",
                b"core.bare" if value.eq_ignore_ascii_case(b"false") || value == b"0" => {}
                b"core.repositoryformatversion" if matches!(value, b"0" | b"1") => {}
                b"core.repositoryformatversion" | b"core.worktree" | b"core.bare" => {
                    return Err(invalid("unsupported source worktree configuration").into());
                }
                key if key.starts_with(b"extensions.") || key.ends_with(b".promisor") => {
                    return Err(invalid("unsupported source repository extension").into());
                }
                _ => {}
            }
        }
        if format != self.format {
            return Err(invalid("recorded commit has a different Git object format").into());
        }
        Ok(())
    }

    pub(super) fn stage(
        &self,
        git: &Git,
        dir: &Path,
        head: &str,
        probe: bool,
    ) -> Result<(), PrepareError> {
        let start = Instant::now();
        git.run(
            dir,
            &[
                "init",
                "--bare",
                "--quiet",
                "--initial-branch=main",
                &format!("--object-format={}", self.format),
            ],
        )?;
        self.validate_metadata(git, dir)?;
        let root = self.objects.handle();
        let output = dir.join("objects");
        let mut copy = CopyObjects {
            git,
            limits: SnapshotLimits::default(),
            files: Vec::new(),
            directories: Vec::new(),
        };
        let mut found = false;
        let list = copy.list(root)?;
        for name in &list {
            if name == "pack" || name == "info" {
                continue;
            }
            if !oid(name, 2) {
                return Err(invalid("unrecognized Git object directory").into());
            }
            if probe && !head.starts_with(name) {
                continue;
            }
            let fanout = relative::open_source(root, Path::new(name))?;
            let dst = output.join(name);
            windows_security::create_private(&dst)?;
            for file in copy.list(&fanout)? {
                if !oid(&file, head.len() - 2) {
                    return Err(invalid("unexpected loose Git object name").into());
                }
                let matches = head.starts_with(name) && file == head[2..];
                if !probe || matches {
                    copy.file(&fanout, &file, &dst)?;
                    found |= matches;
                }
            }
        }
        if list.iter().any(|name| name == "pack") {
            let packs = relative::open_source(root, Path::new("pack"))?;
            let files: BTreeSet<_> = copy.list(&packs)?.into_iter().collect();
            for file in &files {
                if file == "multi-pack-index" {
                    continue;
                }
                let (stem, ext) = file
                    .rsplit_once('.')
                    .ok_or_else(|| invalid("invalid pack name"))?;
                if !stem
                    .strip_prefix("pack-")
                    .is_some_and(|s| oid(s, head.len()))
                    || !matches!(ext, "idx" | "pack" | "rev" | "bitmap" | "keep" | "mtimes")
                    || !files.contains(&format!("{stem}.idx"))
                    || !files.contains(&format!("{stem}.pack"))
                {
                    return Err(invalid("unsupported or incomplete Git object pack").into());
                }
                if ext != "idx" || probe && found {
                    continue;
                }
                if probe {
                    let mut index = exact_file(&packs, file)?;
                    if !index_contains(&mut index, head)? {
                        continue;
                    }
                    copy.files.push(index);
                }
                let dst = output.join("pack");
                copy.file(&packs, file, &dst)?;
                copy.file(&packs, &format!("{stem}.pack"), &dst)?;
                found = true;
            }
        }
        if !found {
            return Err(PrepareError::MissingCommit(head.to_owned()));
        }
        self.reject_redirects()?;
        for (dir, originals) in &copy.directories {
            git.check()?;
            if names(dir, originals.len())? != *originals {
                return Err(invalid("Git object names changed during the copy").into());
            }
        }
        let copied_bytes = SnapshotLimits::default().bytes - copy.limits.bytes;
        drop(copy);
        // Neither a filename nor an index entry proves the exact object.
        if git.run(dir, &["cat-file", "-t", head]).as_deref().ok() != Some(b"commit\n") {
            return Err(PrepareError::MissingCommit(head.to_owned()));
        }
        let contents = git.run(dir, &["cat-file", "commit", head])?;
        let expected = git.input(
            dir,
            &["hash-object", "-t", "commit", "--stdin"],
            &contents,
            None,
        )?;
        if expected != format!("{head}\n").as_bytes() {
            return Err(invalid("recorded commit failed object verification").into());
        }
        tracing::debug!(
            probe,
            copied_bytes,
            elapsed_ms = start.elapsed().as_millis(),
            "prepared private Git object input"
        );
        Ok(())
    }
}

struct CopyObjects<'a> {
    git: &'a Git,
    limits: SnapshotLimits,
    files: Vec<File>,
    directories: Vec<(File, Vec<String>)>,
}

impl CopyObjects<'_> {
    fn list(&mut self, dir: &File) -> io::Result<Vec<String>> {
        self.git.check()?;
        let names = names(dir, self.limits.entries)?;
        self.limits.entries = self
            .limits
            .entries
            .checked_sub(names.len())
            .ok_or(io::ErrorKind::FileTooLarge)?;
        self.directories.push((dir.try_clone()?, names.clone()));
        Ok(names)
    }

    fn file(&mut self, dir: &File, name: &str, dst: &Path) -> io::Result<()> {
        self.git.check()?;
        let mut input = exact_file(dir, name)?;
        let length = input.metadata()?.len();
        self.limits.bytes = self
            .limits
            .bytes
            .checked_sub(length)
            .ok_or(io::ErrorKind::FileTooLarge)?;
        let mut output = File::create_new(dst.join(name))?;
        if io::copy(&mut input, &mut output)? != length {
            return Err(invalid("Git object changed while being copied"));
        }
        self.files.push(input);
        Ok(())
    }
}

// v2 pack-index lookup is a hint only. Bound both the offset and comparison
// count before seeking, then verify the commit from the private object store.
fn index_contains(index: &mut File, head: &str) -> io::Result<bool> {
    let mut header = [0; 1032];
    index.read_exact(&mut header)?;
    if &header[..8] != b"\xfftOc\0\0\0\x02" {
        return Err(invalid("unsupported Git pack index"));
    }
    let size = (head.len() / 2) as u64;
    let mut lower = 0u64;
    let mut upper = u64::from(u32::from_be_bytes(header[1028..].try_into().unwrap()));
    if upper > 4_000_000 || 1032 + upper * (size + 8) + 2 * size > index.metadata()?.len() {
        return Err(invalid("invalid Git pack index length"));
    }
    let target: Vec<u8> = (0..head.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&head[i..i + 2], 16).expect("head was validated"))
        .collect();
    let mut entry = vec![0; target.len()];
    while lower < upper {
        let mid = lower + (upper - lower) / 2;
        index.seek(SeekFrom::Start(1032 + mid * size))?;
        index.read_exact(&mut entry)?;
        match entry.cmp(&target) {
            std::cmp::Ordering::Equal => return Ok(true),
            std::cmp::Ordering::Less => lower = mid + 1,
            std::cmp::Ordering::Greater => upper = mid,
        }
    }
    Ok(false)
}

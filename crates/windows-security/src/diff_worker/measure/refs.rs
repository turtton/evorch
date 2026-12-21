//! The prepared origin uses the files backend. Loose refs take precedence
//! over packed values. Never resolve symbolic refs or follow an alternate.
mod history;
use super::*;
use crate::git_head::{Query as HeadQuery, Revision};
use crate::measurement::{MAX_REFS, check_ref, oid};

type Refs = BTreeMap<String, String>;

fn put(refs: &mut Refs, hash: Kind, name: &str, id: &str) -> io::Result<()> {
    check_ref(name)?;
    if refs.len() >= MAX_REFS
        || !oid(id, hash.len_in_hex())
        || refs.insert(name.to_owned(), id.to_owned()).is_some()
    {
        return Err(unsupported());
    }
    Ok(())
}

fn packed(origin: &Path, hash: Kind) -> io::Result<Refs> {
    let mut refs = Refs::new();
    let file = origin.join("packed-refs");
    if file.try_exists()? {
        let data = read(&file, 1 << 20)?;
        let text = std::str::from_utf8(&data).map_err(|_| unsupported())?;
        let mut can_peel = false;
        for (n, line) in text.lines().enumerate() {
            if n == 0 && line.starts_with("# pack-refs with:") {
                continue;
            }
            if let Some(id) = line.strip_prefix('^') {
                if !can_peel || !oid(id, hash.len_in_hex()) {
                    return Err(unsupported());
                }
                can_peel = false;
            } else {
                let (id, name) = line.split_once(' ').ok_or_else(unsupported)?;
                put(&mut refs, hash, name, id)?;
                can_peel = true;
            }
        }
    }
    Ok(refs)
}

pub(super) fn collect(origin: &Path, hash: Kind, budget: &mut Budget) -> io::Result<Refs> {
    let mut refs = packed(origin, hash)?;
    let mut loose = Refs::new();
    let mut pending = vec![("refs".to_owned(), 0)];
    let mut remaining = Budget(MAX_ENTRIES);
    while let Some((prefix, depth)) = pending.pop() {
        if depth >= MAX_DEPTH {
            return Err(unsupported());
        }
        for item in fs::read_dir(origin.join(&prefix))? {
            remaining.consume(1)?;
            let item = item?;
            let part = item.file_name().into_string().map_err(|_| unsupported())?;
            let name = format!("{prefix}/{part}");
            check_ref(&name)?;
            let kind = item.file_type()?;
            if kind.is_dir() {
                pending.push((name, depth + 1));
            } else if kind.is_file() {
                let data = read(&item.path(), 128)?;
                let text = std::str::from_utf8(&data).map_err(|_| unsupported())?;
                put(
                    &mut loose,
                    hash,
                    &name,
                    text.strip_suffix('\n').unwrap_or(text),
                )?;
            } else {
                return Err(unsupported());
            }
        }
    }
    refs.extend(loose);
    if refs.len() > MAX_REFS {
        return Err(unsupported());
    }
    let store = objects(origin, hash)?;
    let mut seen = HashSet::new();
    let mut names = index::Names::default();
    let mut buf = Vec::new();
    for (name, value) in &refs {
        names.insert(name)?;
        let id = ObjectId::from_hex(value.as_bytes()).map_err(|_| unsupported())?;
        if seen.insert(id) {
            let obj = store.find(&id, &mut buf).map_err(|_| unsupported())?;
            budget.consume(obj.data.len())?;
            if gix_object::compute_hash(hash, obj.kind, obj.data).map_err(|_| unsupported())? != id
            {
                return Err(unsupported());
            }
        }
    }
    Ok(refs)
}

struct Tip<'a> {
    id: ObjectId,
    commit: gix_object::CommitRef<'a>,
}

struct Head<'a> {
    branch: Option<String>,
    tip: Option<Tip<'a>>,
}

// HEAD queries never need the index or working files. Only a blob lookup
// needs the tree, with the same object and traversal bounds as status.
pub(in crate::diff_worker) fn query_head(root: &Path, query: HeadQuery) -> io::Result<Vec<u8>> {
    let git = root.join(".git");
    let settings = repository::validate(&git, config::Purpose::Head)?;
    match &query {
        HeadQuery::Log(_) if settings.partial || settings.custom_history => {
            return Err(unsupported());
        }
        HeadQuery::Commit { revision, short }
            if settings.partial && (*short || *revision != Revision::HEAD) =>
        {
            return Err(unsupported());
        }
        HeadQuery::Blob(revision, _) if settings.partial && *revision != Revision::HEAD => {
            return Err(unsupported());
        }
        _ => {}
    }
    let hash = settings.format;
    let store = objects(&git, hash)?;
    let mut budget = Budget(512 << 20);
    let mut buf = Vec::new();
    let head = resolve(
        &git,
        &store,
        hash,
        &mut budget,
        query != HeadQuery::Branch,
        &packed(&git, hash)?,
        &mut buf,
    )?;
    let mut output = Vec::new();
    let select = |revision, budget: &mut Budget| {
        let tip = head.tip.as_ref().ok_or_else(unsupported)?;
        history::select(
            &git,
            &store,
            tip,
            crate::git_patch::CommitBase::from(revision),
            budget,
        )
    };
    match query {
        HeadQuery::Commit { revision, short } => {
            let (id, _) = select(revision, &mut budget)?;
            if short {
                writeln!(output, "{}", history::abbreviate(&git, &store, id)?)?;
            } else {
                writeln!(output, "{id}")?;
            }
        }
        HeadQuery::Blob(revision, path) => {
            let (_, tree) = select(revision, &mut budget)?;
            let tree = tree::flatten(&store, tree, &mut budget, tree::Gitlinks::Opaque)?;
            // A gitlink is never a file, even if it names a local blob.
            let Some(&(0o100644 | 0o100755, id)) = tree.get(&path) else {
                return Err(unsupported());
            };
            let mut data = Vec::new();
            let blob = original(&store, id, &mut data)?;
            budget.consume(blob.len())?;
            output.extend_from_slice(blob);
        }
        HeadQuery::Log(options) => {
            return history::report(
                &git,
                &store,
                head.tip.ok_or_else(unsupported)?,
                options,
                &mut budget,
            );
        }
        HeadQuery::Branch => {
            if let Some(branch) = head.branch {
                writeln!(output, "{branch}")?;
            }
        }
    }
    Ok(output)
}

/// Resolve both endpoints against one checked HEAD in the same snapshot.
pub(super) fn comparison_trees(
    git: &Path,
    store: &gix_odb::Handle,
    hash: Kind,
    budget: &mut Budget,
    base: crate::git_patch::CommitBase,
) -> io::Result<(ObjectId, ObjectId)> {
    let mut buf = Vec::new();
    let tip = resolve(
        git,
        store,
        hash,
        budget,
        true,
        &packed(git, hash)?,
        &mut buf,
    )?
    .tip
    .ok_or_else(unsupported)?;
    let (_, before) = history::select(git, store, &tip, base, budget)?;
    Ok((before, tip.commit.tree()))
}

pub(super) fn head_tree(
    git: &Path,
    store: &gix_odb::Handle,
    settings: &config::Settings,
    budget: &mut Budget,
) -> io::Result<(Option<String>, Option<ObjectId>)> {
    let mut buf = Vec::new();
    let hash = settings.format;
    let packed = packed(git, hash)?;
    let mut head = resolve(git, store, hash, budget, false, &packed, &mut buf)?;
    // Only status -b collects the branch settings. Never fetch, execute
    // refspecs or use remote URLs. Both refs refer to this same snapshot.
    if let Some(branch) = &mut head.branch
        && let Some(target) = settings.branches.upstream(branch)?
    {
        let short = format!("origin/{target}");
        let upstream = format!("refs/remotes/{short}");
        check_ref(&upstream)?;
        // Git prints a longer name when the short form is ambiguous.
        // Do not guess which abbreviation wins or follow a symbolic ref.
        for name in [
            short.clone(),
            format!("refs/{short}"),
            format!("refs/tags/{short}"),
            format!("refs/heads/{short}"),
            format!("{upstream}/HEAD"),
        ] {
            if packed.keys().any(|key| key.eq_ignore_ascii_case(&name))
                || git.join(name).try_exists()?
            {
                return Err(unsupported());
            }
        }
        branch.push_str("...");
        branch.push_str(&short);
        match lookup(git, &upstream, &packed, hash)? {
            None => branch.push_str(" [gone]"),
            Some(id) => {
                let tip = head.tip.as_ref().ok_or_else(unsupported)?;
                if id != tip.id {
                    let (ahead, behind) = history::divergence(git, store, tip, id, budget)?;
                    match (ahead, behind) {
                        (0, 0) => return Err(unsupported()),
                        (a, 0) => branch.push_str(&format!(" [ahead {a}]")),
                        (0, b) => branch.push_str(&format!(" [behind {b}]")),
                        (a, b) => branch.push_str(&format!(" [ahead {a}, behind {b}]")),
                    }
                }
            }
        }
    }
    Ok((head.branch, head.tip.map(|t| t.commit.tree())))
}

/// Resolve only HEAD. Do not walk remote refs, use the reflog, or ask
/// Git to fetch a missing object. A missing branch ref is unborn. A
/// missing commit object is an error, even for a branch-name request.
fn resolve<'a>(
    git: &Path,
    store: &gix_odb::Handle,
    hash: Kind,
    budget: &mut Budget,
    require_unambiguous: bool,
    packed: &Refs,
    buf: &'a mut Vec<u8>,
) -> io::Result<Head<'a>> {
    if require_unambiguous {
        // Git also tries each of these spellings for a revision token.
        // Refuse ambiguous input instead of silently ignoring a warning.
        for name in [
            "refs/HEAD",
            "refs/tags/HEAD",
            "refs/heads/HEAD",
            "refs/remotes/HEAD",
            "refs/remotes/HEAD/HEAD",
        ] {
            if packed.keys().any(|key| key.eq_ignore_ascii_case(name))
                || git.join(name).try_exists()?
            {
                return Err(unsupported());
            }
        }
    }
    if git.join("refs/replace").try_exists()?
        || packed.keys().any(|name| name.starts_with("refs/replace/"))
    {
        return Err(unsupported());
    }
    let head = ref_line(&git.join("HEAD"))?;
    let (branch, id) = if let Some(name) = head.strip_prefix("ref: ") {
        check_ref(name)?;
        let branch = name.strip_prefix("refs/heads/").ok_or_else(unsupported)?;
        (Some(branch.to_owned()), lookup(git, name, packed, hash)?)
    } else {
        (None, Some(parse_id(&head, hash)?))
    };
    Ok(Head {
        branch,
        tip: id
            .map(|id| verified_commit(store, id, budget, buf))
            .transpose()?,
    })
}

fn ref_line(path: &Path) -> io::Result<String> {
    let mut data = read(path, 4096)?;
    if data.last() == Some(&b'\n') {
        data.pop();
    }
    String::from_utf8(data).map_err(|_| unsupported())
}

fn parse_id(value: &str, hash: Kind) -> io::Result<ObjectId> {
    if !oid(value, hash.len_in_hex()) {
        return Err(unsupported());
    }
    let id = ObjectId::from_hex(value.as_bytes()).map_err(|_| unsupported())?;
    if id.is_null() {
        return Err(unsupported());
    }
    Ok(id)
}

fn lookup(git: &Path, name: &str, packed: &Refs, hash: Kind) -> io::Result<Option<ObjectId>> {
    if name.split('/').count() > MAX_DEPTH {
        return Err(unsupported());
    }
    let mut names = index::Names::default();
    for key in packed.keys() {
        names.insert(key)?;
    }
    names.check_spelling(name)?;
    let mut path = git.to_owned();
    // Check each spelling before using a case-insensitive filesystem.
    for part in name.split('/') {
        let mut found = false;
        for child in fs::read_dir(&path)? {
            let actual = child?
                .file_name()
                .into_string()
                .map_err(|_| unsupported())?;
            if actual == part {
                found = true;
            } else if actual.eq_ignore_ascii_case(part) {
                return Err(unsupported());
            }
        }
        path.push(part);
        if !found {
            if path.try_exists()? {
                return Err(unsupported());
            }
            break;
        }
    }
    let loose = git.join(name);
    if loose.try_exists()? {
        return Ok(Some(parse_id(&ref_line(&loose)?, hash)?));
    }
    packed
        .get(name)
        .map(|value| parse_id(value, hash))
        .transpose()
}

fn verified_commit<'a>(
    store: &gix_odb::Handle,
    id: ObjectId,
    budget: &mut Budget,
    buf: &'a mut Vec<u8>,
) -> io::Result<Tip<'a>> {
    let hash = id.kind();
    let object = store.find(&id, buf).map_err(|_| unsupported())?;
    budget.consume(object.data.len())?;
    if object.kind != gix_object::Kind::Commit
        || gix_object::compute_hash(hash, object.kind, object.data).map_err(|_| unsupported())?
            != id
    {
        return Err(unsupported());
    }
    let commit = gix_object::CommitRef::from_bytes(object.data, hash).map_err(|_| unsupported())?;
    Ok(Tip { id, commit })
}

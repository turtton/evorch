//! The prepared origin uses the files backend. Loose refs take precedence
//! over packed values. Never resolve symbolic refs or follow an alternate.
use super::*;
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

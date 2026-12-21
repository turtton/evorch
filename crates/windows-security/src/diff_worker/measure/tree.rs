//! Verify each object reached from the host-supplied tree and compute the
//! result using Git's canonical directory ordering, without writing an index.
use super::*;
use gix_object::{Tree, TreeRef, WriteTo, tree::Entry};

pub(super) type Base = BTreeMap<String, (u32, ObjectId)>;

pub(super) fn flatten(
    store: &gix_odb::Handle,
    start: ObjectId,
    budget: &mut Budget,
) -> io::Result<Base> {
    let mut pending = vec![(String::new(), start, 0)];
    let mut remaining = Budget(MAX_ENTRIES);
    let mut path_bytes = Budget(32 << 20);
    let mut base = Base::new();
    let mut buf = Vec::new();
    while let Some((prefix, id, depth)) = pending.pop() {
        if depth >= MAX_DEPTH {
            return Err(unsupported());
        }
        let obj = store.find(&id, &mut buf).map_err(|_| unsupported())?;
        budget.consume(obj.data.len())?;
        if obj.kind != gix_object::Kind::Tree
            || gix_object::compute_hash(id.kind(), obj.kind, obj.data).map_err(|_| unsupported())?
                != id
        {
            return Err(unsupported());
        }
        let tree = TreeRef::from_bytes(obj.data, id.kind()).map_err(|_| unsupported())?;
        remaining.consume(tree.entries.len())?;
        if !tree.entries.windows(2).all(|w| w[0] < w[1]) {
            return Err(unsupported());
        }
        for entry in tree.entries {
            let part = std::str::from_utf8(entry.filename).map_err(|_| unsupported())?;
            crate::relative::check_long_name(part)?;
            let name = format!("{prefix}{part}");
            path_bytes.consume(name.len())?;
            if part.eq_ignore_ascii_case(".git")
                || (part.eq_ignore_ascii_case(".gitattributes") && name != ".gitattributes")
            {
                return Err(unsupported());
            }
            let mode = u32::from(entry.mode.value());
            match mode {
                0o040000 => pending.push((format!("{name}/"), entry.oid.to_owned(), depth + 1)),
                0o100644 | 0o100755 => {
                    if base.insert(name, (mode, entry.oid.to_owned())).is_some() {
                        return Err(unsupported());
                    }
                }
                _ => return Err(unsupported()),
            }
        }
    }
    let mut names = index::Names::default();
    for name in base.keys() {
        names.insert(name)?;
    }
    Ok(base)
}

#[derive(Default)]
pub(super) struct Builder(BTreeMap<String, Tree>);

impl Builder {
    pub(super) fn add(&mut self, path: &str, mode: u32, oid: ObjectId) -> io::Result<()> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        self.0
            .entry(parent.to_owned())
            .or_default()
            .entries
            .push(Entry {
                filename: name.into(),
                mode: mode.try_into().map_err(|_| unsupported())?,
                oid,
            });
        Ok(())
    }

    pub(super) fn finish(mut self, hash: Kind) -> io::Result<ObjectId> {
        self.0.entry(String::new()).or_default();
        let mut bytes = Vec::new();
        // A child sorts after its parent. Pop it first, hash it and attach
        // just its ID to the parent. Empty directories have no Git entry.
        while let Some((path, mut tree)) = self.0.pop_last() {
            tree.entries.sort_unstable();
            bytes.clear();
            tree.write_to(&mut bytes)?;
            let id = gix_object::compute_hash(hash, gix_object::Kind::Tree, &bytes)
                .map_err(|_| unsupported())?;
            if path.is_empty() {
                return Ok(id);
            }
            self.add(&path, 0o040000, id)?;
        }
        Err(unsupported())
    }
}

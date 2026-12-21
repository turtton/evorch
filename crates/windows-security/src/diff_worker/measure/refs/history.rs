//! A bounded history of verified commits. No revision expressions, external
//! formatters, reflog, replacement objects, or index and worktree reads.
use super::*;
use crate::git_head::{Format, History};

pub(super) fn report(
    git: &Path,
    store: &gix_odb::Handle,
    first: Tip<'_>,
    options: History,
    budget: &mut Budget,
) -> io::Result<Vec<u8>> {
    if git.join("shallow").try_exists()? || git.join("info/grafts").try_exists()? {
        return Err(unsupported());
    }
    let width = if options.format == Format::Short {
        abbreviation_width(git, store)?
    } else {
        0
    };
    let mut output = patch::Patch::default();
    let mut buf = Vec::new();
    let mut seen = HashSet::new();
    let mut append = |tip: Tip<'_>, last: bool| -> io::Result<Option<ObjectId>> {
        let id = tip.id;
        if !seen.insert(id) {
            return Err(unsupported());
        }
        let commit = tip.commit;
        if commit.encoding.is_some_and(|name| {
            !name.eq_ignore_ascii_case(b"utf-8") && !name.eq_ignore_ascii_case(b"utf8")
        }) || commit.message.contains(&0)
        {
            return Err(unsupported());
        }
        let message = std::str::from_utf8(commit.message).map_err(|_| unsupported())?;
        match options.format {
            Format::Id => write!(output, "{id}")?,
            Format::Message => output.write_all(message.as_bytes())?,
            style => {
                match style {
                    Format::Oneline => write!(output, "{id} ")?,
                    Format::Short => write!(output, "{} ", short_id(store, id, width)?)?,
                    _ => {}
                }
                subject(&mut output, message)?;
            }
        }
        writeln!(output)?;
        if last {
            return Ok(None);
        }
        // Never silently substitute a first-parent walk for Git's merge order.
        if !options.first_parent && commit.parents.len() > 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "use git log --first-parent to traverse a merge in isolation",
            ));
        }
        Ok(commit.parents().next())
    };
    let mut parent = append(first, options.count == 1)?;
    for step in 1..options.count {
        let Some(id) = parent else { break };
        parent = append(
            verified_commit(store, id, budget, &mut buf)?,
            step + 1 == options.count,
        )?;
    }
    Ok(output.0)
}

fn subject(out: &mut impl Write, message: &str) -> io::Result<()> {
    let mut started = false;
    for line in message.split('\n') {
        let line = line.trim_end_matches([' ', '\t', '\r']);
        if line.is_empty() {
            if started {
                break;
            }
            continue;
        }
        if started {
            out.write_all(b" ")?;
        }
        out.write_all(line.as_bytes())?;
        started = true;
    }
    Ok(())
}

// Git sizes automatic abbreviations from the approximate *packed* object
// count. Require a complete set of ordinary pack/index pairs.
fn abbreviation_width(git: &Path, store: &gix_odb::Handle) -> io::Result<usize> {
    let packs = git.join("objects/pack");
    if packs.try_exists()? {
        for entry in fs::read_dir(packs)? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| unsupported())?;
            if name.to_ascii_lowercase().starts_with("multi-pack-index") {
                return Err(unsupported());
            }
            let path = entry.path();
            let other = match path.extension().and_then(|s| s.to_str()) {
                Some("idx") => "pack",
                Some("pack") => "idx",
                _ => continue,
            };
            if !entry.file_type()?.is_file() || !path.with_extension(other).is_file() {
                return Err(unsupported());
            }
        }
    }
    let packed = store.packed_object_count().map_err(|_| unsupported())?;
    Ok(width(packed))
}

fn width(packed: u64) -> usize {
    (u64::BITS - packed.leading_zeros()).div_ceil(2).max(7) as usize
}

fn short_id(store: &gix_odb::Handle, id: ObjectId, width: usize) -> io::Result<String> {
    for n in width..=id.kind().len_in_hex() {
        let prefix = gix_hash::Prefix::new(&id, n).map_err(|_| unsupported())?;
        match store
            .lookup_prefix(prefix, None)
            .map_err(|_| unsupported())?
        {
            Some(Ok(found)) if found == id => return Ok(prefix.to_string()),
            Some(Err(())) => continue,
            _ => return Err(unsupported()),
        }
    }
    Err(unsupported())
}

#[test]
fn automatic_width_uses_packed_object_count_boundaries() {
    for (count, expected) in [(0, 7), (16383, 7), (16384, 8), (65535, 8), (65536, 9)] {
        assert_eq!(width(count), expected);
    }
}

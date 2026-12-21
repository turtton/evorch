use super::{config::Settings, *};
use std::io::Read;
pub(super) fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "isolated Git requires a local worktree and a self-contained .git directory",
    )
}

pub(super) fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size > limit {
        return Err(unsupported());
    }
    let mut data = vec![0; size as usize];
    file.read_exact(&mut data)?;
    Ok(data)
}

pub(super) fn layout(git: &Path) -> io::Result<()> {
    common_layout(git)?;
    pack_layout(git, None)?;
    worktree_layout(git, false, true).map(|_| ())
}

fn common_layout(git: &Path) -> io::Result<()> {
    // A primary checkout may own other worktrees. Its own index, HEAD
    // and objects stay local. Never open the links recorded in worktrees/
    // or resolve a .git file in a secondary checkout.
    if !git.is_dir() {
        return Err(unsupported());
    }
    for entry in [
        "commondir",
        "gitdir",
        "index.lock",
        "config.lock",
        "config.worktree.lock",
        "info/attributes",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        if git.join(entry).try_exists()? {
            return Err(unsupported());
        }
    }
    Ok(())
}

// Only metadata operations can inspect promisor packs. Require the marker
// and its ordinary siblings by their actual directory spellings, including
// on case-insensitive volumes. Nothing in a marker supplies an object or URL.
fn pack_layout(git: &Path, partial: Option<Kind>) -> io::Result<()> {
    let packs = git.join("objects/pack");
    let mut parts = HashMap::<String, u8>::new();
    if packs.try_exists()? {
        for item in fs::read_dir(&packs)? {
            let item = item?;
            let path = item.path();
            let Some(ext) = path.extension() else {
                continue;
            };
            let marker = ext.eq_ignore_ascii_case("promisor");
            let Some(hash) = partial else {
                if marker {
                    return Err(unsupported());
                }
                continue;
            };
            let bit = match ext.to_str() {
                Some("promisor") => 4,
                Some("pack") => 2,
                Some("idx") => 1,
                _ if marker
                    || ext.eq_ignore_ascii_case("pack")
                    || ext.eq_ignore_ascii_case("idx") =>
                {
                    return Err(unsupported());
                }
                _ => continue,
            };
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix("pack-"))
                .ok_or_else(unsupported)?;
            if !crate::measurement::oid(name, hash.len_in_hex())
                || !item.file_type()?.is_file()
                || (!marker && item.metadata()?.len() == 0)
            {
                return Err(unsupported());
            }
            let mask = parts.entry(name.to_owned()).or_default();
            if *mask & bit != 0 {
                return Err(unsupported());
            }
            *mask |= bit;
            if parts.len() > 4096 {
                return Err(unsupported());
            }
        }
    }
    if partial.is_some()
        && (!parts.values().any(|&m| m == 7) || parts.values().any(|&m| !matches!(m, 3 | 7)))
    {
        return Err(unsupported());
    }
    Ok(())
}

fn worktree_layout(git: &Path, sparse: bool, require_cone: bool) -> io::Result<bool> {
    let local = git.join("config.worktree");
    let patterns = git.join("info/sparse-checkout");
    if sparse {
        if !patterns.is_file() {
            return Err(unsupported());
        }
        return config::sparse_worktree(&read(&local, 16 << 10)?, require_cone);
    }
    if local.try_exists()? || patterns.try_exists()? {
        return Err(unsupported());
    }
    Ok(false)
}

pub(super) fn validate(git: &Path, purpose: config::Purpose) -> io::Result<Settings> {
    common_layout(git)?;
    let config = git.join("config");
    let mut settings = if config.try_exists()? {
        Settings::parse(&read(&config, 1024 * 1024)?, purpose)?
    } else {
        Settings::default()
    };
    pack_layout(git, settings.partial.then_some(settings.format))?;
    settings.sparse_index =
        worktree_layout(git, settings.worktree_config, !purpose.metadata_only())?;
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promisor_packs_require_complete_matching_triples_only_for_inspection() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path();
        let packs = git.join("objects/pack");
        fs::create_dir_all(&packs).unwrap();
        let probe = || validate(git, config::Purpose::IndexOnly);
        let config = git.join("config");
        fs::write(&config,b"[core]\nrepositoryformatversion=1\n[remote \"origin\"]\npromisor=true\npartialclonefilter=blob:none\n").unwrap();
        assert!(probe().is_err());
        let base = packs.join(format!("pack-{}", "f".repeat(40)));
        fs::write(base.with_extension("promisor"), b"").unwrap();
        assert!(probe().is_err());
        fs::write(base.with_extension("pack"), b"pack").unwrap();
        assert!(probe().is_err());
        fs::write(base.with_extension("idx"), b"").unwrap();
        assert!(probe().is_err());
        fs::write(base.with_extension("idx"), b"index").unwrap();
        assert!(probe().unwrap().partial);
        assert!(layout(git).is_err());
        for extra in [
            "pack-short.promisor".to_owned(),
            format!("pack-{}.promisor", "b".repeat(40)),
            format!("pack-{}.idx", "b".repeat(40)),
            format!("pack-{}.PROMISOR", "b".repeat(40)),
            format!("pack-{}.promisor", "b".repeat(64)),
        ] {
            fs::write(packs.join(&extra), b"bad").unwrap();
            assert!(probe().is_err(), "{extra}");
            fs::remove_file(packs.join(&extra)).unwrap();
        }
        let marker = base.with_extension("promisor");
        fs::remove_file(&marker).unwrap();
        assert!(probe().is_err());
        fs::create_dir(&marker).unwrap();
        assert!(probe().is_err());
        fs::remove_dir(&marker).unwrap();
        fs::write(&marker, b"").unwrap();
        fs::remove_file(&config).unwrap();
        assert!(probe().is_err());
    }
}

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
    // A primary checkout may own other worktrees. Its own index, HEAD
    // and objects stay local. Never open the links recorded in worktrees/
    // or resolve a .git file in a secondary checkout.
    if !git.is_dir() {
        return Err(unsupported());
    }
    for entry in [
        "commondir",
        "gitdir",
        "config.worktree",
        "index.lock",
        "info/sparse-checkout",
        "info/attributes",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        if git.join(entry).try_exists()? {
            return Err(unsupported());
        }
    }
    let packs = git.join("objects/pack");
    if packs.try_exists()? {
        for item in fs::read_dir(&packs)? {
            if item?
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("promisor"))
            {
                return Err(unsupported());
            }
        }
    }
    Ok(())
}

pub(super) fn validate(git: &Path, status: bool) -> io::Result<Settings> {
    layout(git)?;
    let config = git.join("config");
    if config.try_exists()? {
        Settings::parse(&read(&config, 1024 * 1024)?, status)
    } else {
        Ok(Settings::default())
    }
}

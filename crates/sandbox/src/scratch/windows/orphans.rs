//! Orphan collection never resolves a payload path. Directory leases and
//! markers stay pinned through the last payload deletion.
use crate::scratch::{
    IDENTITY_MARKER,
    marker::{Format, Kind, LIMIT, MARKER, TTL, owner_digest},
    not_private,
};
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::SystemTime,
};
use windows_security::{
    relative::{self, Removal},
    validate_private_file, verify_private,
};

pub(super) static STOP: AtomicBool = AtomicBool::new(false);
pub(super) static RETRY: AtomicBool = AtomicBool::new(false);

fn active() -> io::Result<()> {
    if STOP.load(Ordering::Acquire) {
        RETRY.store(true, Ordering::Release);
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn matches_kind(name: &str) -> Option<Kind> {
    let hex = |s: &str, len| {
        s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let uuid = |s: &str| {
        uuid::Uuid::parse_str(s).is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == s)
    };
    if let Some(id) = name.strip_prefix("evo-attachments-user-") {
        return hex(id, 64).then_some(Kind::Attachments);
    }
    if let Some(id) = name.strip_prefix("evo-user-") {
        return if hex(id, 8) {
            Some(Kind::Fixed)
        } else {
            uuid(id).then_some(Kind::Ephemeral)
        };
    }
    uuid(name.strip_prefix("evo-")?).then_some(Kind::Standalone)
}

fn read(file: &File) -> io::Result<Vec<u8>> {
    validate_private_file(file)?;
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(not_private());
    }
    Ok(data)
}

struct Guard {
    owner: Option<PathBuf>,
    identity: Option<Removal>,
}

impl Guard {
    fn new(root: &File, name: &str, format: Format) -> io::Result<Self> {
        let mut identity = None;
        let owner = match (format.kind, format.owner) {
            (Kind::Ephemeral | Kind::Standalone, None) => None,
            (kind @ (Kind::Fixed | Kind::Attachments), Some(bytes)) => {
                let digest = owner_digest(&bytes);
                let expected = if kind == Kind::Fixed {
                    let proof = Removal::open(root, Path::new(IDENTITY_MARKER))?;
                    if read(proof.file())? != digest.as_bytes() {
                        return Err(not_private());
                    }
                    identity = Some(proof);
                    format!("evo-user-{}", &digest[..8])
                } else {
                    format!("evo-attachments-user-{digest}")
                };
                if name != expected {
                    return Err(not_private());
                }
                let path = PathBuf::from(String::from_utf8(bytes).map_err(|_| not_private())?);
                if !path.is_absolute() || path.file_name().is_none() {
                    return Err(not_private());
                }
                Some(path)
            }
            _ => return Err(not_private()),
        };
        Ok(Self { owner, identity })
    }

    fn check(&self) -> io::Result<()> {
        active()?;
        self.owner_gone()
    }

    fn owner_gone(&self) -> io::Result<()> {
        if let Some(owner) = &self.owner {
            // Missing drives, inaccessible parents and dangling links cannot
            // establish absence. Only the leaf may be missing.
            let _pins = relative::pin_parents(owner)?;
            match owner.symlink_metadata() {
                Err(error) if error.raw_os_error() == Some(2) => {}
                _ => return Err(not_private()),
            }
        }
        Ok(())
    }

    fn clear(&self, dir: &File, depth: usize, budget: &mut usize) -> io::Result<()> {
        self.check()?;
        if depth >= 64 {
            return Err(not_private());
        }
        let entries = crate::pinned::enumerate_from_start(dir, (*budget + 1).min(8193))?;
        if entries.len() > 8192 || entries.len() > *budget {
            return Err(not_private());
        }
        *budget -= entries.len();
        for name in entries {
            if depth == 0
                && (name == MARKER || (self.identity.is_some() && name == IDENTITY_MARKER))
            {
                continue;
            }
            active()?;
            let entry = Removal::open(dir, Path::new(&name))?;
            if entry.file().metadata()?.is_dir() {
                self.clear(entry.file(), depth + 1, budget)?;
            }
            self.check()?;
            entry.remove()?;
        }
        Ok(())
    }
}

fn expired(now: SystemTime, modified: SystemTime) -> bool {
    now.duration_since(modified).is_ok_and(|age| age > TTL)
}

fn collect(base: &File, name: &str, kind: Kind, now: SystemTime) -> io::Result<()> {
    // CreateDirectory and the first lease are separate operations. Do not
    // acquire DELETE access while a new root is still being initialized.
    let modified = relative::private_child_modified(base, Path::new(name), Path::new(MARKER))?;
    if !expired(now, modified) {
        return Ok(());
    }
    // Authorize from scratch after acquiring exclusive removal handles.
    let root = Removal::open(base, Path::new(name))?;
    verify_private(root.file())?;
    if !root.file().metadata()?.is_dir() {
        return Err(not_private());
    }
    let marker = Removal::open(root.file(), Path::new(MARKER))?;
    let format: Format = serde_json::from_slice(&read(marker.file())?)?;
    if format.version != 1
        || format.kind != kind
        || !expired(now, marker.file().metadata()?.modified()?)
    {
        return Ok(());
    }
    let guard = Guard::new(root.file(), name, format)?;
    let mut budget = 65536;
    guard.clear(root.file(), 0, &mut budget)?;
    finish(guard, marker, root, || {})
}

// Once teardown has removed the first piece of ownership evidence, a
// resumed scan could no longer authenticate the root. Honor cancellation
// only before that point. Owner reappearance still stops every mutation.
fn finish(
    mut guard: Guard,
    marker: Removal,
    root: Removal,
    after_proof: impl FnOnce(),
) -> io::Result<()> {
    guard.check()?;
    if let Some(proof) = guard.identity.take() {
        proof.remove()?;
    }
    after_proof();
    guard.owner_gone()?;
    marker.remove()?;
    guard.owner_gone()?;
    root.remove()
}

pub(super) fn scan(base: &Path) -> io::Result<()> {
    active()?;
    let now = SystemTime::now();
    let dir = relative::open_root(base)?;
    for name in crate::pinned::list_directory_names_bounded(&dir, 65536)? {
        active()?;
        if let Some(name) = name.to_str()
            && let Some(kind) = matches_kind(name)
            && let Err(error) = collect(&dir, name, kind, now)
        {
            tracing::debug!(%error, %name, "retained Windows scratch root");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScratchRoot;
    use std::fs;

    #[test]
    fn a_live_lease_allows_age_probe_but_excludes_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = tmp.path().join("config");
        let digest = owner_digest(owner.as_os_str().as_encoded_bytes());
        let root =
            ScratchRoot::fixed_for_owner_in(tmp.path(), &digest[..8], &digest, &owner).unwrap();
        root.prepare("thread").unwrap();
        let base = relative::open_root(tmp.path()).unwrap();
        let name = Path::new(root.parent().file_name().unwrap());
        let modified = relative::private_child_modified(&base, name, Path::new(MARKER)).unwrap();
        let now = modified + TTL;
        assert!(!expired(now, modified));
        collect(&base, name.to_str().unwrap(), Kind::Fixed, now).unwrap();
        assert!(Removal::open(&base, name).is_err());
    }

    #[test]
    fn stop_before_teardown_retains_proof_and_stop_after_proof_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = tmp.path().join("config");
        let digest = owner_digest(owner.as_os_str().as_encoded_bytes());
        let scratch =
            ScratchRoot::fixed_for_owner_in(tmp.path(), &digest[..8], &digest, &owner).unwrap();
        let payload = scratch.prepare("thread").unwrap();
        let path = scratch.parent().to_owned();
        drop(scratch);
        let base = relative::open_root(tmp.path()).unwrap();
        let open = || {
            let name = path.file_name().unwrap().to_str().unwrap();
            let root = Removal::open(&base, Path::new(name)).unwrap();
            let marker = Removal::open(root.file(), Path::new(MARKER)).unwrap();
            let format = serde_json::from_slice(&read(marker.file()).unwrap()).unwrap();
            let guard = Guard::new(root.file(), name, format).unwrap();
            (guard, marker, root)
        };
        let (guard, marker, root) = open();
        guard.check().unwrap();
        // Ownership is checked again even while an exclusive root is held.
        fs::create_dir(&owner).unwrap();
        let mut budget = 100;
        assert!(guard.clear(root.file(), 0, &mut budget).is_err());
        assert!(payload.exists());
        fs::remove_dir(owner).unwrap();
        guard.clear(root.file(), 0, &mut budget).unwrap();
        STOP.store(true, Ordering::Release);
        assert!(finish(guard, marker, root, || panic!("already stopped")).is_err());
        STOP.store(false, Ordering::Release);
        assert!(RETRY.swap(false, Ordering::AcqRel));
        let (guard, marker, root) = open();
        finish(guard, marker, root, || STOP.store(true, Ordering::Release)).unwrap();
        STOP.store(false, Ordering::Release);
        assert!(!path.exists());
    }
}

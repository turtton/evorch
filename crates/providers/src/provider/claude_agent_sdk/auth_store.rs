//! The credential store of a dedicated profile, opened once and judged through that one
//! descriptor (R3 of stage 1C).
//!
//! A check of a path and a later use of the same path are two lookups, and anything that can
//! rename between them makes the second one land elsewhere. So the store is opened by walking
//! its plain absolute path component by component without following a link
//! ([`sandbox::pinned::open_absolute_directory`]); the owners and modes of every directory above
//! it, the store itself and every entry in it are read on that descriptor; and the descriptor
//! is kept until the session stops. The bridge looks at what the sandbox mounted under the
//! name and refuses to start Claude Code unless it is this very directory (`StoreChanged`).
//!
//! What may be in the store is a closed list, from what Claude Code was seen to put there
//! (2.1.329: `sidecars/claude-agent-sdk/GATE.md`, "R3 observations"; the pinned 2.1.355 puts
//! nothing else: "Pin 0.3.355 / 2.1.355"): names, kinds, owners, modes, link counts and sizes,
//! never values:
//!
//! | entry | kind | mode | size |
//! |---|---|---|---|
//! | `.credentials.json` | file, nlink 1 | no group/other bits | at most 64 KiB |
//! | `.credentials.json.tmp.<8 hex>` | file, nlink 1 | no group/other bits | at most 64 KiB |
//! | `.oauth_refresh.lock` | empty directory, nlink 2 | no group/other write | |
//! | `.oauth_refresh.lock.owner` | file, nlink 1 | no group/other write | at most 4 KiB |
//! | `.oauth_refresh.lock.owner.tmp.<8 hex>` | file, nlink 1 | no group/other write | at most 4 KiB |
//! | `.storage-write.lock` | empty directory, nlink 2 | no group/other write | |
//!
//! Everything else (an unknown name, a link, a FIFO, a hard-linked file, a directory with
//! content, a file of someone else) is refused. The lock and the temporary entries come and
//! go while a refresh runs, so an entry that vanishes between the listing and the look at it
//! is looked for again, a few times; nothing else is retried. The host never removes, repairs
//! or changes the mode of anything in the store.

use std::{
    ffi::OsStr,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    time::Duration,
};

use sandbox::pinned::{self, ChildKind, ChildMeta};

use super::auth::{ProfileProblem, StoreIdentity};

pub(super) const CREDENTIALS_FILE: &str = ".credentials.json";
const CREDENTIALS_TMP: &str = ".credentials.json.tmp.";
const REFRESH_LOCK: &str = ".oauth_refresh.lock";
const REFRESH_LOCK_OWNER: &str = ".oauth_refresh.lock.owner";
const REFRESH_LOCK_OWNER_TMP: &str = ".oauth_refresh.lock.owner.tmp.";
const STORAGE_WRITE_LOCK: &str = ".storage-write.lock";
const MAX_CREDENTIAL_BYTES: u64 = 64 * 1024;
const MAX_OWNER_BYTES: u64 = 4 * 1024;
/// How often the store is listed again when a lock or temporary entry vanished under it.
const LISTINGS: usize = 3;
const RELIST_PAUSE: Duration = Duration::from_millis(20);

/// The entries a store may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryKind {
    Credentials,
    CredentialsTemp,
    RefreshLock,
    RefreshLockOwner,
    RefreshLockOwnerTemp,
    StorageWriteLock,
}

fn eight_hex(rest: &str) -> bool {
    rest.len() == 8
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl EntryKind {
    pub(super) fn of(name: &str) -> Option<Self> {
        match name {
            CREDENTIALS_FILE => Some(Self::Credentials),
            REFRESH_LOCK => Some(Self::RefreshLock),
            REFRESH_LOCK_OWNER => Some(Self::RefreshLockOwner),
            STORAGE_WRITE_LOCK => Some(Self::StorageWriteLock),
            _ => {
                if let Some(rest) = name.strip_prefix(CREDENTIALS_TMP) {
                    return eight_hex(rest).then_some(Self::CredentialsTemp);
                }
                name.strip_prefix(REFRESH_LOCK_OWNER_TMP)
                    .filter(|rest| eight_hex(rest))
                    .map(|_| Self::RefreshLockOwnerTemp)
            }
        }
    }

    /// Whether the entry may legitimately be gone when it is looked at after the listing.
    const fn transient(self) -> bool {
        !matches!(self, Self::Credentials)
    }

    const fn is_directory(self) -> bool {
        matches!(self, Self::RefreshLock | Self::StorageWriteLock)
    }
}

/// Whether `meta` is an acceptable `kind` entry of a store owned by `owner`. Pure, so that
/// owners and modes that cannot be made in a test are tried on metadata alone.
pub(super) fn judge(kind: EntryKind, meta: &ChildMeta, owner: u32) -> Result<(), ProfileProblem> {
    let no_special_bits = meta.mode & 0o7000 == 0;
    match kind {
        EntryKind::Credentials | EntryKind::CredentialsTemp => {
            let private = meta.kind == ChildKind::File
                && meta.uid == owner
                && meta.mode & 0o077 == 0
                && no_special_bits
                && meta.nlink == 1
                && meta.size <= MAX_CREDENTIAL_BYTES;
            if private {
                Ok(())
            } else if kind == EntryKind::Credentials {
                Err(ProfileProblem::CredentialsNotPrivate)
            } else {
                Err(ProfileProblem::ForeignContent)
            }
        }
        EntryKind::RefreshLockOwner | EntryKind::RefreshLockOwnerTemp => {
            let fine = meta.kind == ChildKind::File
                && meta.uid == owner
                && meta.mode & 0o022 == 0
                && no_special_bits
                && meta.nlink == 1
                && meta.size <= MAX_OWNER_BYTES;
            fine.then_some(()).ok_or(ProfileProblem::ForeignContent)
        }
        EntryKind::RefreshLock | EntryKind::StorageWriteLock => {
            let fine = meta.kind == ChildKind::Directory
                && meta.uid == owner
                && meta.mode & 0o022 == 0
                && no_special_bits
                && meta.nlink == 2;
            fine.then_some(()).ok_or(ProfileProblem::ForeignContent)
        }
    }
}

/// The metadata of the credential file that tells one version of it from another. Kept in
/// the host's memory only: it is in no frame, binding or persisted record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Generation {
    dev: u64,
    ino: u64,
    ctime: (i64, i64),
    mtime: (i64, i64),
    size: u64,
}

impl Generation {
    pub(super) fn of(meta: &ChildMeta) -> Self {
        Self {
            dev: meta.dev,
            ino: meta.ino,
            ctime: (meta.ctime_sec, meta.ctime_nsec),
            mtime: (meta.mtime_sec, meta.mtime_nsec),
            size: meta.size,
        }
    }
}

/// An opened store: its descriptor, the plain path it was opened by (used only to name the
/// mount), its identity and who owns it.
#[derive(Debug)]
pub(super) struct PreparedStore {
    fd: OwnedFd,
    path: PathBuf,
    identity: StoreIdentity,
    owner: u32,
}

impl PreparedStore {
    /// Opens `path` by walking it and judges everything above and at the store: every
    /// directory above is a directory of this user or root that no one else can rename
    /// entries in (a sticky directory is fine), the store itself is a private directory of
    /// this user, and it does not overlap the run's own `run_config_dir`. The entries inside
    /// are judged by [`Self::inspect`].
    pub(super) fn open(path: &Path, run_config_dir: &Path) -> Result<Self, ProfileProblem> {
        let owner = std::fs::metadata(run_config_dir)
            .map_err(|_| ProfileProblem::OverlapsRun)
            .map(|meta| std::os::unix::fs::MetadataExt::uid(&meta))?;
        let pinned_dir =
            pinned::open_absolute_directory(path).map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => ProfileProblem::DirectoryMissing,
                _ if error.kind() == std::io::ErrorKind::InvalidInput
                    || pinned::is_path_changed(&error) =>
                {
                    ProfileProblem::PathNotPlain
                }
                _ => ProfileProblem::DirectoryMissing,
            })?;
        let store = &pinned_dir.meta;
        if store.kind != ChildKind::Directory || store.mode & 0o077 != 0 || store.uid != owner {
            return Err(ProfileProblem::DirectoryNotPrivate);
        }
        for ancestor in &pinned_dir.ancestors {
            let ours = ancestor.uid == owner || ancestor.uid == 0;
            let replaceable = ancestor.mode & 0o022 != 0 && ancestor.mode & 0o1000 == 0;
            if ancestor.kind != ChildKind::Directory || !ours || replaceable {
                return Err(ProfileProblem::UntrustedAncestor);
            }
        }
        let run = std::fs::canonicalize(run_config_dir).map_err(|_| ProfileProblem::OverlapsRun)?;
        let run_meta = std::fs::metadata(&run).map_err(|_| ProfileProblem::OverlapsRun)?;
        let same_directory = std::os::unix::fs::MetadataExt::dev(&run_meta) == store.dev
            && std::os::unix::fs::MetadataExt::ino(&run_meta) == store.ino;
        if same_directory || run.starts_with(path) || path.starts_with(&run) {
            return Err(ProfileProblem::OverlapsRun);
        }
        Ok(Self {
            identity: StoreIdentity {
                dev: store.dev,
                ino: store.ino,
            },
            owner,
            path: path.to_path_buf(),
            fd: pinned_dir.fd,
        })
    }

    pub(super) fn identity(&self) -> StoreIdentity {
        self.identity.clone()
    }

    /// The plain path the store was opened by: it names the mount, nothing more.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Judges every entry of the store, through the descriptor, against the closed list.
    pub(super) fn inspect(&self) -> Result<(), ProfileProblem> {
        for listing in 0..LISTINGS {
            if listing > 0 {
                std::thread::sleep(RELIST_PAUSE);
            }
            if self.inspect_once()? {
                return Ok(());
            }
        }
        Err(ProfileProblem::StoreUnstable)
    }

    /// `Ok(true)` when every entry was judged, `Ok(false)` when a lock or temporary entry
    /// vanished while it was looked at.
    fn inspect_once(&self) -> Result<bool, ProfileProblem> {
        let names =
            pinned::list_directory_names(&self.fd).map_err(|_| ProfileProblem::DirectoryMissing)?;
        let mut credentials = false;
        let mut vanished = false;
        for name in &names {
            let kind = name
                .to_str()
                .and_then(EntryKind::of)
                .ok_or(ProfileProblem::ForeignContent)?;
            match pinned::stat_child_meta(&self.fd, name) {
                Ok(meta) => judge(kind, &meta, self.owner)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if kind.transient() {
                        vanished = true;
                        continue;
                    }
                    return Err(ProfileProblem::CredentialsMissing);
                }
                Err(_) => return Err(ProfileProblem::ForeignContent),
            }
            if kind.is_directory() && !self.empty_directory(name)? {
                vanished = true;
            }
            credentials |= kind == EntryKind::Credentials;
        }
        if vanished {
            return Ok(false);
        }
        if credentials {
            Ok(true)
        } else {
            Err(ProfileProblem::CredentialsMissing)
        }
    }

    /// Whether the lock directory `name` is empty. `Ok(false)` when it is gone.
    fn empty_directory(&self, name: &OsStr) -> Result<bool, ProfileProblem> {
        let dir = match pinned::open_child_directory(&self.fd, name) {
            Ok(dir) => dir,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(ProfileProblem::ForeignContent),
        };
        let inside =
            pinned::list_directory_names(&dir).map_err(|_| ProfileProblem::ForeignContent)?;
        if inside.is_empty() {
            Ok(true)
        } else {
            Err(ProfileProblem::ForeignContent)
        }
    }

    /// The generation of the credential file now, or `None` when it cannot be judged (it is
    /// gone, a link, of someone else, not private).
    pub(super) fn generation(&self) -> Option<Generation> {
        let meta = pinned::stat_child_meta(&self.fd, OsStr::new(CREDENTIALS_FILE)).ok()?;
        judge(EntryKind::Credentials, &meta, self.owner).ok()?;
        Some(Generation::of(&meta))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(kind: ChildKind, mode: u32, uid: u32, nlink: u64, size: u64) -> ChildMeta {
        ChildMeta {
            kind,
            mode,
            size,
            uid,
            nlink,
            dev: 1,
            ino: 2,
            ctime_sec: 3,
            ctime_nsec: 4,
            mtime_sec: 5,
            mtime_nsec: 6,
        }
    }

    const ME: u32 = 1000;

    // Given: the names the pinned CLI was seen to use and names that only look like them
    // When: they are classified
    // Then: the six known shapes are known; a prefix, a suffix of another length, upper-case hex,
    //       a nested path and unknown names are not
    #[test]
    fn only_the_observed_names_are_known() {
        let known = [
            (".credentials.json", EntryKind::Credentials),
            (".credentials.json.tmp.a0854f7d", EntryKind::CredentialsTemp),
            (".oauth_refresh.lock", EntryKind::RefreshLock),
            (".oauth_refresh.lock.owner", EntryKind::RefreshLockOwner),
            (
                ".oauth_refresh.lock.owner.tmp.040a86cf",
                EntryKind::RefreshLockOwnerTemp,
            ),
            (".storage-write.lock", EntryKind::StorageWriteLock),
        ];
        for (name, kind) in known {
            assert_eq!(EntryKind::of(name), Some(kind), "{name}");
        }
        for name in [
            ".credentials.json.",
            ".credentials.json.bak",
            ".credentials.json.tmp.A0854F7D",
            ".credentials.json.tmp.a0854f7",
            ".credentials.json.tmp.a0854f7d0",
            ".credentials.json.tmp.a0854f7d/x",
            ".oauth_refresh.lock.owner.tmp.zzzzzzzz",
            ".oauth_refresh.lock.extra",
            ".claude.json",
            "credentials.json",
            "",
        ] {
            assert_eq!(EntryKind::of(name), None, "{name:?}");
        }
    }

    // Given: metadata a store entry may have, and one change at a time to each property
    // When: each is judged
    // Then: the observed shapes pass; a wrong kind, owner, mode, link count or size, and a
    //       special bit, fail, and the credential file's failure is its own problem
    #[test]
    fn each_entry_is_judged_on_kind_owner_mode_links_and_size() {
        use ChildKind::{Directory, File, Other, Symlink};
        let file = |mode, uid, nlink, size| meta(File, mode, uid, nlink, size);
        let dir = |mode, uid, nlink| meta(Directory, mode, uid, nlink, 4096);
        assert_eq!(
            judge(EntryKind::Credentials, &file(0o100_600, ME, 1, 265), ME),
            Ok(())
        );
        assert_eq!(
            judge(EntryKind::CredentialsTemp, &file(0o100_600, ME, 1, 265), ME),
            Ok(())
        );
        assert_eq!(
            judge(
                EntryKind::RefreshLockOwner,
                &file(0o100_644, ME, 1, 189),
                ME
            ),
            Ok(())
        );
        assert_eq!(
            judge(
                EntryKind::RefreshLockOwnerTemp,
                &file(0o100_644, ME, 1, 188),
                ME
            ),
            Ok(())
        );
        assert_eq!(
            judge(EntryKind::RefreshLock, &dir(0o040_755, ME, 2), ME),
            Ok(())
        );
        assert_eq!(
            judge(EntryKind::StorageWriteLock, &dir(0o040_755, ME, 2), ME),
            Ok(())
        );

        let credential_failures = [
            file(0o100_644, ME, 1, 265),
            file(0o100_660, ME, 1, 265),
            file(0o100_600, ME + 1, 1, 265),
            file(0o100_600, ME, 2, 265),
            file(0o100_600, ME, 1, 65 * 1024),
            file(0o104_600, ME, 1, 265),
            meta(Directory, 0o040_700, ME, 2, 4096),
            meta(Symlink, 0o120_777, ME, 1, 10),
            meta(Other, 0o010_600, ME, 1, 0),
        ];
        for failing in &credential_failures {
            assert_eq!(
                judge(EntryKind::Credentials, failing, ME),
                Err(ProfileProblem::CredentialsNotPrivate),
                "{failing:?}"
            );
            assert_eq!(
                judge(EntryKind::CredentialsTemp, failing, ME),
                Err(ProfileProblem::ForeignContent),
                "{failing:?}"
            );
        }
        let lock_failures = [
            (EntryKind::RefreshLockOwner, file(0o100_664, ME, 1, 189)),
            (EntryKind::RefreshLockOwner, file(0o100_644, ME + 1, 1, 189)),
            (EntryKind::RefreshLockOwner, file(0o100_644, ME, 2, 189)),
            (EntryKind::RefreshLockOwner, file(0o100_644, ME, 1, 5000)),
            (EntryKind::RefreshLockOwner, dir(0o040_755, ME, 2)),
            (EntryKind::RefreshLockOwnerTemp, file(0o100_646, ME, 1, 188)),
            (EntryKind::RefreshLock, file(0o100_644, ME, 1, 10)),
            (EntryKind::RefreshLock, dir(0o040_775, ME, 2)),
            (EntryKind::RefreshLock, dir(0o040_757, ME, 2)),
            (EntryKind::RefreshLock, dir(0o040_755, ME + 1, 2)),
            (EntryKind::RefreshLock, dir(0o040_755, ME, 3)),
            (EntryKind::StorageWriteLock, dir(0o041_755, ME, 2)),
            (
                EntryKind::StorageWriteLock,
                meta(Symlink, 0o120_777, ME, 1, 10),
            ),
        ];
        for (kind, failing) in &lock_failures {
            assert_eq!(
                judge(*kind, failing, ME),
                Err(ProfileProblem::ForeignContent),
                "{kind:?} {failing:?}"
            );
        }
    }

    // Given: two versions of the credential file's metadata
    // When: they are compared as generations
    // Then: each of the five properties alone tells them apart
    #[test]
    fn every_property_of_a_generation_matters() {
        let base = meta(ChildKind::File, 0o100_600, ME, 1, 265);
        let same = Generation::of(&base);
        assert_eq!(same, Generation::of(&base));
        let changes: [fn(&mut ChildMeta); 7] = [
            |m| m.dev += 1,
            |m| m.ino += 1,
            |m| m.ctime_sec += 1,
            |m| m.ctime_nsec += 1,
            |m| m.mtime_sec += 1,
            |m| m.mtime_nsec += 1,
            |m| m.size += 1,
        ];
        for change in changes {
            let mut other = base;
            change(&mut other);
            assert_ne!(Generation::of(&other), same);
        }
        // What is not a generation: the owner, the mode and the link count (judged apart).
        let mut other = base;
        other.nlink = 7;
        other.uid = 5;
        assert_eq!(Generation::of(&other), same);
    }
}

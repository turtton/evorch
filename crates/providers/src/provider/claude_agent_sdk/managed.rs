//! The managed profile of the SDK backend: where it lives, what its disk state means, and how a
//! sign-in is made permanent (ADR 0048, sign-in).
//!
//! `<config dir>/claude-agent-sdk/p-<hex32>/` (private) holds, for one provider:
//!
//! - `account`: the account the profile is bound to, `acct-<32 hex>\n`. Written once, by the
//!   first sign-in, **before** the credential, and never changed: one profile is one account
//!   (a different one is a new provider).
//! - `store/`: the credential store of the pinned CLI (`.credentials.json` and what it keeps
//!   beside it, see [`super::auth_store`]).
//! - the host's own short-lived name `account.tmp.<16 hex>`, and, beside the profiles in the
//!   managed root, `signin-<16 hex>/` (a sign-in's staging area, which belongs to no profile
//!   until it is saved), removed by [`clean_leftovers`] at the core's start.
//!
//! What the disk says is read, never cached ([`ManagedProfile::readiness`]):
//!
//! | `account` | `store/` | `.credentials.json` | state |
//! |---|---|---|---|
//! | none | none | | [`Readiness::SignInRequired`] bound to nothing |
//! | A | any | none | [`Readiness::SignInRequired`] bound to A |
//! | A | yes | yes | [`Readiness::Ready`] |
//! | none | yes | any | [`Readiness::BindingLost`]: refused, and a sign-in does not repair it |
//! | unreadable, against the rules, or not the pinned value | any | any | [`Readiness::RecordUnreadable`] |
//!
//! The host writes inside the store exactly once, at [`ManagedProfile::commit`]: one `renameat`
//! of the checked credential. It never reads the store's contents.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::{ffi::OsStr, io::Write};

use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::{fd::OwnedFd, unix::fs::MetadataExt};

use super::auth::AccountId;
#[cfg(unix)]
use sandbox::pinned::{self, ChildKind};

const ROOT: &str = "claude-agent-sdk";
const ACCOUNT: &str = "account";
const STORE: &str = "store";
const CREDENTIALS: &str = ".credentials.json";
const ACCOUNT_TMP: &str = "account.tmp.";
const SIGN_IN: &str = "signin-";
/// A record is `acct-` and 32 hex digits and a newline; anything longer is not one.
const MAX_RECORD_BYTES: u64 = 64;

/// What the disk says about a managed profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// Bound to this account, with a credential in its store.
    Ready(AccountId),
    /// No usable credential: signing in is the way on. Bound to an account once one signed in.
    SignInRequired { bound: Option<AccountId> },
    /// The store is there and the record of its account is not: whose credential it holds is
    /// unknown. Never repaired by a sign-in; the way on is a new provider.
    BindingLost,
    /// The record cannot be read, is against the rules, or is not the account this core pinned.
    RecordUnreadable,
}

/// Why a sign-in could not be made permanent. Nothing here carries a credential or an account.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error("the profile's record of its account is missing or unreadable: add a new provider")]
    Unbound(ReadinessRefusal),
    #[error("the profile is bound to another account")]
    DifferentAccount,
    #[error("the sign-in could not be saved")]
    Io(#[source] std::io::Error),
}

/// Which refusing state the profile was in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadinessRefusal {
    BindingLost,
    RecordUnreadable,
}

/// One managed profile's directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedProfile {
    dir: PathBuf,
}

#[cfg(windows)]
impl ManagedProfile {
    pub fn readiness(&self, _pinned: Option<&AccountId>) -> Readiness {
        Readiness::RecordUnreadable
    }

    pub fn commit(&self, _account: &AccountId, _checked: &Path) -> Result<(), CommitError> {
        Err(CommitError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            super::NO_ISOLATION,
        )))
    }
}

// No staging directories can be created without an isolated sign-in process.
#[cfg(windows)]
pub fn clean_leftovers(_root: &Path) {}

impl ManagedProfile {
    /// The profile `name` below `config_dir`. The directory name is a digest of the name, so
    /// that nothing of the name is in a path and two names never meet.
    pub fn locate(config_dir: &Path, name: &str) -> Self {
        let digest = Sha256::digest(name.as_bytes());
        let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
        Self {
            dir: managed_root(config_dir).join(format!("p-{hex}")),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The credential store the launcher mounts.
    pub fn store(&self) -> PathBuf {
        self.dir.join(STORE)
    }

    /// Whether a sign-in of `account` could be made this profile's now, judged on the disk as it
    /// is and writing nothing: a profile that is not there, or not bound, or bound to `account`
    /// can take it; one bound to another account, one that lost its record and one whose record
    /// cannot be read cannot. [`Self::commit`] judges the same again when it writes.
    ///
    /// # Errors
    /// [`CommitError::DifferentAccount`] or [`CommitError::Unbound`].
    pub fn precheck(&self, account: &AccountId) -> Result<(), CommitError> {
        self.judge(account).map(|_| ())
    }

    /// [`Self::precheck`], and whether the profile is already bound to `account`.
    fn judge(&self, account: &AccountId) -> Result<bool, CommitError> {
        let bound = match self.readiness(None) {
            Readiness::BindingLost => {
                return Err(CommitError::Unbound(ReadinessRefusal::BindingLost));
            }
            Readiness::RecordUnreadable => {
                return Err(CommitError::Unbound(ReadinessRefusal::RecordUnreadable));
            }
            Readiness::Ready(bound) => Some(bound),
            Readiness::SignInRequired { bound } => bound,
        };
        if bound.as_ref().is_some_and(|bound| bound != account) {
            return Err(CommitError::DifferentAccount);
        }
        Ok(bound.is_some())
    }

    /// What the disk says now. `pinned` is the account this core has already shown for the
    /// profile; a record that says another is unreadable, not a new binding.
    #[cfg(unix)]
    pub fn readiness(&self, pinned: Option<&AccountId>) -> Readiness {
        let dir = match pinned::open_absolute_directory(&self.dir) {
            Ok(dir) => dir.fd,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Readiness::SignInRequired { bound: None };
            }
            Err(_) => return Readiness::RecordUnreadable,
        };
        let record = match read_record(&dir) {
            Ok(record) => record,
            Err(_) => return Readiness::RecordUnreadable,
        };
        let store = match pinned::stat_child_meta(&dir, OsStr::new(STORE)) {
            Ok(meta) if meta.kind == ChildKind::Directory => Some(true),
            Ok(_) => return Readiness::RecordUnreadable,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Readiness::RecordUnreadable,
        };
        let Some(account) = record else {
            return if store.is_some() {
                Readiness::BindingLost
            } else {
                Readiness::SignInRequired { bound: None }
            };
        };
        if pinned.is_some_and(|pinned| *pinned != account) {
            return Readiness::RecordUnreadable;
        }
        let credentials = store.is_some()
            && pinned::open_child_directory(&dir, OsStr::new(STORE))
                .ok()
                .is_some_and(|store| {
                    pinned::stat_child_meta(&store, OsStr::new(CREDENTIALS))
                        .is_ok_and(|meta| meta.kind == ChildKind::File)
                });
        if credentials {
            Readiness::Ready(account)
        } else {
            Readiness::SignInRequired {
                bound: Some(account),
            }
        }
    }

    /// Makes a sign-in permanent: the checked credential (in `checked`, a store directory that
    /// holds `.credentials.json`) becomes this profile's, bound to `account`. The caller holds
    /// the settings writer's lock, so no other save runs; nothing is read from the store.
    ///
    /// The account is written (and made durable) before the credential moves: a failure at any
    /// point before the last step leaves the profile unbound or bound and without a credential,
    /// never with a credential nobody can name. A profile that already has an account takes only
    /// that account's credential; one that has a store and no account is refused.
    ///
    /// # Errors
    /// [`CommitError`]; the profile is then in a state [`Self::readiness`] reads honestly, and
    /// is never `Ready` unless the last step happened.
    #[cfg(unix)]
    pub fn commit(&self, account: &AccountId, checked: &Path) -> Result<(), CommitError> {
        let io = CommitError::Io;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode_private()
            .create(&self.dir)
            .map_err(io)?;
        let dir = pinned::open_absolute_directory(&self.dir)
            .map_err(CommitError::Io)?
            .fd;
        let bound = self.judge(account)?;
        if !bound {
            write_record(&dir, account).map_err(CommitError::Io)?;
        }
        let store = open_or_make_store(&dir).map_err(CommitError::Io)?;
        let from = pinned::open_absolute_directory(checked)
            .map_err(CommitError::Io)?
            .fd;
        step(Step::CredentialRename).map_err(CommitError::Io)?;
        rustix::fs::renameat(&from, CREDENTIALS, &store, CREDENTIALS)
            .map_err(|error| CommitError::Io(std::io::Error::from(error)))
    }
}

/// The managed root below `config_dir`: where the profiles' directories and the sign-ins'
/// staging areas are made. The config directory is resolved first, so that no name in the path
/// is a link the host did not look at.
pub fn managed_root(config_dir: &Path) -> PathBuf {
    config_dir
        .canonicalize()
        .unwrap_or_else(|_| config_dir.to_path_buf())
        .join(ROOT)
}

/// Whether `name` is `prefix` and 16 hex digits: the shape of a name the host chose at random.
pub(super) fn is_host_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|rest| rest.len() == 16 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The prefix of a sign-in's staging area in the managed root.
pub(super) const STAGING_PREFIX: &str = SIGN_IN;

/// Removes what a sign-in or a record write that a crash cut off left: in the managed `root`
/// the staging areas (`signin-<16 hex>`), and in each profile's directory (`p-<32 hex>`) the
/// temporary records (`account.tmp.<16 hex>`). Only names of the host's own exact
/// shape are touched, nothing else. The root is entered by descriptor without following a link
/// anywhere on its path (a root that is, or sits below, a link is left alone), and everything
/// below it is listed and removed through descriptors. Run at the core's start, before any
/// sign-in can be running.
#[cfg(unix)]
pub fn clean_leftovers(root: &Path) {
    if let Ok(dir) = pinned::open_absolute_directory(root) {
        clean_root(&dir.fd);
    }
}

#[cfg(unix)]
fn clean_root(root: &OwnedFd) {
    let Ok(names) = pinned::list_directory_names(root) else {
        return;
    };
    for name in names {
        let Some(text) = name.to_str() else { continue };
        let Ok(meta) = pinned::stat_child_meta(root, &name) else {
            continue;
        };
        if meta.kind != ChildKind::Directory {
            continue;
        }
        if is_host_name(text, SIGN_IN) {
            let _ = remove_tree(root, &name, 0);
        } else if is_profile_name(text)
            && let Ok(profile) = pinned::open_child_directory(root, &name)
        {
            clean_temporary_records(&profile);
        }
    }
}

#[cfg(unix)]
fn clean_temporary_records(profile: &OwnedFd) {
    let Ok(names) = pinned::list_directory_names(profile) else {
        return;
    };
    for name in names {
        let Some(text) = name.to_str() else { continue };
        let is_file =
            pinned::stat_child_meta(profile, &name).is_ok_and(|meta| meta.kind == ChildKind::File);
        if is_file && is_host_name(text, ACCOUNT_TMP) {
            let _ = pinned::remove_child_file(profile, &name);
        }
    }
}

/// `p-` and 32 hex digits: the name of a profile's directory, exactly.
fn is_profile_name(name: &str) -> bool {
    name.strip_prefix("p-")
        .is_some_and(|rest| rest.len() == 32 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Removes `name` below `parent` and all it holds, through descriptors: a link is removed, never
/// entered. Absent is not an error.
#[cfg(unix)]
pub(super) fn remove_tree(parent: &OwnedFd, name: &OsStr, depth: u32) -> std::io::Result<()> {
    let kind = match pinned::stat_child_meta(parent, name) {
        Ok(meta) => meta.kind,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if kind != ChildKind::Directory {
        return rustix::fs::unlinkat(parent, name, rustix::fs::AtFlags::empty())
            .map_err(std::io::Error::from);
    }
    if depth > 8 {
        return Err(std::io::Error::other("the tree is nested too deep"));
    }
    let dir = pinned::open_child_directory(parent, name)?;
    for child in pinned::list_directory_names(&dir)? {
        remove_tree(&dir, &child, depth + 1)?;
    }
    rustix::fs::unlinkat(parent, name, rustix::fs::AtFlags::REMOVEDIR).map_err(std::io::Error::from)
}

#[cfg(unix)]
trait PrivateDir {
    fn mode_private(&mut self) -> &mut Self;
}

#[cfg(unix)]
impl PrivateDir for std::fs::DirBuilder {
    fn mode_private(&mut self) -> &mut Self {
        std::os::unix::fs::DirBuilderExt::mode(self, 0o700)
    }
}

#[cfg(unix)]
fn read_record(dir: &OwnedFd) -> std::io::Result<Option<AccountId>> {
    let name = OsStr::new(ACCOUNT);
    let file = match pinned::open_child_file(dir, name) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    let ours = rustix::process::getuid().as_raw();
    let fine = meta.is_file()
        && meta.nlink() == 1
        && meta.uid() == ours
        && meta.mode() & 0o7077 == 0
        && meta.len() <= MAX_RECORD_BYTES;
    if !fine {
        return Err(std::io::Error::other("the record is against the rules"));
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::Read::take(file, MAX_RECORD_BYTES), &mut text)?;
    text.strip_suffix('\n')
        .and_then(AccountId::parse)
        .map(Some)
        .ok_or_else(|| std::io::Error::other("the record is not an account"))
}

/// `account.tmp.<16 hex>` written and synced, renamed to `account`, and the directory synced:
/// the record is durable when this returns.
#[cfg(unix)]
fn write_record(dir: &OwnedFd, account: &AccountId) -> std::io::Result<()> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|error| std::io::Error::other(error.to_string()))?;
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let temp = format!("{ACCOUNT_TMP}{hex}");
    let mut file = pinned::create_child_file(
        dir,
        OsStr::new(&temp),
        &std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    let written = (|| {
        step(Step::RecordWrite)?;
        file.write_all(format!("{}\n", account.as_str()).as_bytes())?;
        step(Step::RecordSync)?;
        file.sync_all()?;
        step(Step::RecordRename)?;
        rustix::fs::renameat(dir, temp.as_str(), dir, ACCOUNT).map_err(std::io::Error::from)?;
        step(Step::DirectorySync)?;
        rustix::fs::fsync(dir).map_err(std::io::Error::from)
    })();
    if written.is_err() {
        let _ = pinned::remove_child_file(dir, OsStr::new(&temp));
    }
    written
}

/// The profile's `store/`, made private when it is not there, and judged: a directory of this
/// user that nobody else can enter.
#[cfg(unix)]
fn open_or_make_store(dir: &OwnedFd) -> std::io::Result<OwnedFd> {
    step(Step::StoreMake)?;
    match rustix::fs::mkdirat(dir, STORE, rustix::fs::Mode::from_raw_mode(0o700)) {
        Ok(()) => {
            step(Step::StoreDirectorySync)?;
            rustix::fs::fsync(dir).map_err(std::io::Error::from)?;
        }
        Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(std::io::Error::from(error)),
    }
    step(Step::StoreCheck)?;
    let store = pinned::open_child_directory(dir, OsStr::new(STORE))?;
    let meta = pinned::stat_fd_meta(&store)?;
    if meta.kind != ChildKind::Directory
        || meta.uid != rustix::process::getuid().as_raw()
        || meta.mode & 0o077 != 0
    {
        return Err(std::io::Error::other(
            "the store is not a private directory",
        ));
    }
    Ok(store)
}

/// Where a commit can be made to fail, so that each failure point is tried. Tests only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    RecordWrite,
    RecordSync,
    RecordRename,
    DirectorySync,
    StoreMake,
    StoreDirectorySync,
    StoreCheck,
    CredentialRename,
}

#[cfg(feature = "live-test-endpoints")]
thread_local! {
    /// Per thread, so that tests of one process do not arm each other's commits.
    static FAIL_AT: std::cell::Cell<Option<Step>> = const { std::cell::Cell::new(None) };
}

/// Makes the next commit fail at `step` (once), or clears it. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn fail_commit_at_for_tests(step: Option<Step>) {
    FAIL_AT.with(|armed| armed.set(step));
}

#[cfg(feature = "live-test-endpoints")]
fn step(at: Step) -> std::io::Result<()> {
    if FAIL_AT.with(|armed| armed.get()) == Some(at) {
        FAIL_AT.with(|armed| armed.set(None));
        return Err(std::io::Error::other("a failure injected by a test"));
    }
    Ok(())
}

#[cfg(not(feature = "live-test-endpoints"))]
#[allow(clippy::unnecessary_wraps)]
const fn step(_at: Step) -> std::io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn account() -> AccountId {
        AccountId::of_uuids("account-1", "org-1")
    }

    fn other() -> AccountId {
        AccountId::of_uuids("account-2", "org-1")
    }

    struct Fixture {
        _root: tempfile::TempDir,
        profile: ManagedProfile,
        checked: PathBuf,
    }

    fn fixture() -> Fixture {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::Builder::new()
            .prefix("mg")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let profile = ManagedProfile::locate(root.path(), "claude-personal");
        let checked = root.path().join("checked");
        std::fs::create_dir(&checked).unwrap();
        std::fs::set_permissions(&checked, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(checked.join(CREDENTIALS), b"{}").unwrap();
        std::fs::set_permissions(
            checked.join(CREDENTIALS),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        Fixture {
            _root: root,
            profile,
            checked,
        }
    }

    // Given: a profile that was never signed in
    // When: its state is read, and a sign-in is made permanent
    // Then: it needs a sign-in bound to nothing, and afterwards it is ready for that account with
    //       the record durable and the credential in its store
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn a_first_sign_in_binds_the_account_and_then_moves_the_credential() {
        let f = fixture();
        assert_eq!(
            f.profile.readiness(None),
            Readiness::SignInRequired { bound: None }
        );
        f.profile.commit(&account(), &f.checked).unwrap();
        assert_eq!(f.profile.readiness(None), Readiness::Ready(account()));
        assert_eq!(
            std::fs::read_to_string(f.profile.dir().join(ACCOUNT)).unwrap(),
            format!("{}\n", account().as_str())
        );
        assert!(
            !f.checked.join(CREDENTIALS).exists(),
            "the credential moved"
        );
        assert_eq!(
            f.profile.readiness(Some(&other())),
            Readiness::RecordUnreadable,
            "a record that is not the pinned account is not trusted"
        );
    }

    // Given: a profile bound to account A
    // When: account B signs in over it
    // Then: nothing is written, and A's credential is still in place
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn a_different_account_is_refused_and_nothing_is_written() {
        let f = fixture();
        f.profile.commit(&account(), &f.checked).unwrap();
        std::fs::write(f.checked.join(CREDENTIALS), b"{\"b\":1}").unwrap();
        let before = std::fs::read(f.profile.store().join(CREDENTIALS)).unwrap();
        assert!(matches!(
            f.profile.commit(&other(), &f.checked),
            Err(CommitError::DifferentAccount)
        ));
        assert_eq!(
            std::fs::read(f.profile.store().join(CREDENTIALS)).unwrap(),
            before
        );
        assert!(f.checked.join(CREDENTIALS).exists());
    }

    // Given: a profile that was bound and whose record is now gone, with its store left
    // When: it is read, and any account signs in
    // Then: the binding is lost, the sign-in is refused, and the store is not replaced
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn a_lost_record_is_never_repaired_by_a_sign_in() {
        let f = fixture();
        f.profile.commit(&account(), &f.checked).unwrap();
        std::fs::remove_file(f.profile.dir().join(ACCOUNT)).unwrap();
        assert_eq!(f.profile.readiness(None), Readiness::BindingLost);
        std::fs::write(f.checked.join(CREDENTIALS), b"{\"b\":1}").unwrap();
        let before = std::fs::read(f.profile.store().join(CREDENTIALS)).unwrap();
        for who in [account(), other()] {
            assert!(matches!(
                f.profile.commit(&who, &f.checked),
                Err(CommitError::Unbound(ReadinessRefusal::BindingLost))
            ));
        }
        assert_eq!(
            std::fs::read(f.profile.store().join(CREDENTIALS)).unwrap(),
            before
        );
        assert!(!f.profile.dir().join(ACCOUNT).exists());
    }

    // Given: records that are not what the first sign-in writes
    // When: the profile is read
    // Then: each is an unreadable record: a link, a loose mode, a long file, a wrong shape, a
    //       directory and a file with a second name
    #[test]
    fn a_record_against_the_rules_is_unreadable() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let f = fixture();
        std::fs::create_dir_all(f.profile.dir()).unwrap();
        std::fs::set_permissions(f.profile.dir(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let record = f.profile.dir().join(ACCOUNT);
        let write = |bytes: &[u8], mode: u32| {
            let _ = std::fs::remove_file(&record);
            let _ = std::fs::remove_dir(&record);
            std::fs::write(&record, bytes).unwrap();
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let good = format!("{}\n", account().as_str());
        write(good.as_bytes(), 0o644);
        assert_eq!(f.profile.readiness(None), Readiness::RecordUnreadable);
        write(good.as_bytes(), 0o600);
        assert!(matches!(
            f.profile.readiness(None),
            Readiness::SignInRequired { bound: Some(_) }
        ));
        write(b"not-an-account\n", 0o600);
        assert_eq!(f.profile.readiness(None), Readiness::RecordUnreadable);
        write(&[b'a'; 200], 0o600);
        assert_eq!(f.profile.readiness(None), Readiness::RecordUnreadable);
        write(good.trim_end().as_bytes(), 0o600);
        assert_eq!(
            f.profile.readiness(None),
            Readiness::RecordUnreadable,
            "no newline"
        );
        std::fs::remove_file(&record).unwrap();
        symlink("/etc/passwd", &record).unwrap();
        assert_eq!(f.profile.readiness(None), Readiness::RecordUnreadable);
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        assert_eq!(f.profile.readiness(None), Readiness::RecordUnreadable);
        std::fs::remove_dir(&record).unwrap();
        write(good.as_bytes(), 0o600);
        std::fs::hard_link(&record, f.profile.dir().join("second-name")).unwrap();
        assert_eq!(f.profile.readiness(None), Readiness::RecordUnreadable);
    }

    // Given: a commit that fails at each of its steps, one at a time
    // When: the profile is read afterwards and the commit is made again
    // Then: it is never ready after a failure; a failure before the record is renamed leaves it
    //       unbound without a temporary record, one after leaves it bound and without a
    //       credential; the credential has not moved; and a second commit completes it
    #[cfg(feature = "live-test-endpoints")]
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn a_commit_that_fails_anywhere_is_never_ready_and_can_be_made_again() {
        let unbound = Readiness::SignInRequired { bound: None };
        let bound = Readiness::SignInRequired {
            bound: Some(account()),
        };
        let cases = [
            (Step::RecordWrite, unbound.clone()),
            (Step::RecordSync, unbound.clone()),
            (Step::RecordRename, unbound),
            (Step::DirectorySync, bound.clone()),
            (Step::StoreMake, bound.clone()),
            (Step::StoreDirectorySync, bound.clone()),
            (Step::StoreCheck, bound.clone()),
            (Step::CredentialRename, bound),
        ];
        for (at, after) in cases {
            let f = fixture();
            fail_commit_at_for_tests(Some(at));
            let failed = f.profile.commit(&account(), &f.checked);
            assert!(matches!(failed, Err(CommitError::Io(_))), "{at:?}");
            assert_eq!(f.profile.readiness(None), after, "{at:?}");
            assert!(f.checked.join(CREDENTIALS).exists(), "{at:?}: not moved");
            let temporary: Vec<_> = std::fs::read_dir(f.profile.dir())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(ACCOUNT_TMP))
                .collect();
            assert!(temporary.is_empty(), "{at:?}: no temporary record is left");
            f.profile.commit(&account(), &f.checked).unwrap();
            assert_eq!(
                f.profile.readiness(None),
                Readiness::Ready(account()),
                "{at:?}"
            );
            assert!(!f.checked.join(CREDENTIALS).exists());
        }
    }

    // Given: leftovers of a cut-off sign-in (in the root) and of a record write (in a profile),
    //        beside things that are not the host's, and a profile directory whose name is not exactly
    //        `p-<32 hex>`
    // When: they are cleaned
    // Then: only the host's own exact shapes are removed, and each profile's store stays
    #[test]
    fn only_the_hosts_own_leftovers_are_removed() {
        let f = fixture();
        let dir = f.profile.dir();
        std::fs::create_dir_all(dir).unwrap();
        let root = dir.parent().unwrap();
        std::fs::create_dir_all(root.join("signin-0123456789abcdef/check")).unwrap();
        std::fs::create_dir_all(root.join("signin-short")).unwrap();
        std::fs::create_dir_all(root.join("p-not-a-profile-name")).unwrap();
        std::fs::write(
            root.join("p-not-a-profile-name/account.tmp.0123456789abcdef"),
            b"x",
        )
        .unwrap();
        std::fs::write(dir.join("account.tmp.0123456789abcdef"), b"x").unwrap();
        std::fs::write(dir.join("account.tmp.nothex-nothex-xx"), b"x").unwrap();
        std::fs::create_dir_all(dir.join("store")).unwrap();
        std::fs::create_dir_all(dir.join("signin-0123456789abcdef")).unwrap();
        clean_leftovers(root);
        let names = |path: &Path| {
            let mut left: Vec<String> = std::fs::read_dir(path)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            left.sort();
            left
        };
        let profile = dir.file_name().unwrap().to_string_lossy().into_owned();
        let mut expected = vec![
            "p-not-a-profile-name".to_owned(),
            profile,
            "signin-short".to_owned(),
        ];
        expected.sort();
        assert_eq!(names(root), expected);
        assert_eq!(
            names(&root.join("p-not-a-profile-name")),
            ["account.tmp.0123456789abcdef"]
        );
        assert_eq!(
            names(dir),
            [
                "account.tmp.nothex-nothex-xx",
                "signin-0123456789abcdef",
                "store"
            ]
        );
    }

    // Given: a managed root that is a link to a directory holding host-shaped names, a root below
    //        a link, and a profile directory that is a link
    // When: they are cleaned
    // Then: nothing behind a link is entered or removed
    #[test]
    fn a_link_is_never_followed_by_the_cleanup() {
        use std::os::unix::fs::symlink;
        let f = fixture();
        let base = f._root.path();
        let outside = base.join("outside");
        std::fs::create_dir_all(outside.join("signin-0123456789abcdef")).unwrap();
        std::fs::create_dir_all(outside.join("p-0123456789abcdef0123456789abcdef")).unwrap();
        std::fs::write(
            outside.join("p-0123456789abcdef0123456789abcdef/account.tmp.0123456789abcdef"),
            b"x",
        )
        .unwrap();
        let linked_root = base.join("linked-root");
        symlink(&outside, &linked_root).unwrap();
        clean_leftovers(&linked_root);
        clean_leftovers(&linked_root.join("."));
        let below = base.join("linked-parent");
        symlink(base, &below).unwrap();
        clean_leftovers(&below.join("outside"));

        let root = base.join("real-root");
        std::fs::create_dir_all(&root).unwrap();
        symlink(
            outside.join("p-0123456789abcdef0123456789abcdef"),
            root.join("p-fedcba9876543210fedcba9876543210"),
        )
        .unwrap();
        symlink(
            outside.join("signin-0123456789abcdef"),
            root.join("signin-fedcba9876543210"),
        )
        .unwrap();
        clean_leftovers(&root);

        assert!(outside.join("signin-0123456789abcdef").exists());
        assert!(
            outside
                .join("p-0123456789abcdef0123456789abcdef/account.tmp.0123456789abcdef")
                .exists()
        );
        assert!(
            root.join("signin-fedcba9876543210").is_symlink(),
            "a link is left as it is"
        );
    }

    // Given: a profile with a lost record, one bound to another account and a free name
    // When: a sign-in of an account is prechecked
    // Then: the free name and the same account pass; the others are refused, and nothing is written
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn a_precheck_tells_the_states_apart_and_writes_nothing() {
        let f = fixture();
        assert!(f.profile.precheck(&account()).is_ok(), "a free name");
        f.profile.commit(&account(), &f.checked).unwrap();
        assert!(f.profile.precheck(&account()).is_ok(), "the same account");
        assert!(matches!(
            f.profile.precheck(&other()),
            Err(CommitError::DifferentAccount)
        ));
        std::fs::remove_file(f.profile.dir().join(ACCOUNT)).unwrap();
        assert!(matches!(
            f.profile.precheck(&account()),
            Err(CommitError::Unbound(ReadinessRefusal::BindingLost))
        ));
        std::fs::write(f.profile.dir().join(ACCOUNT), b"not a record\n").unwrap();
        assert!(matches!(
            f.profile.precheck(&account()),
            Err(CommitError::Unbound(ReadinessRefusal::RecordUnreadable))
        ));
        let fresh = ManagedProfile::locate(
            f.profile.dir().parent().unwrap().parent().unwrap(),
            "another",
        );
        assert!(fresh.precheck(&account()).is_ok());
        assert!(!fresh.dir().exists(), "a precheck makes nothing");
    }
}

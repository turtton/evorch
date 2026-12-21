use super::*;
use std::{ffi::OsString, fs, io, os::windows::ffi::OsStringExt, path::PathBuf};

pub(super) struct PrivateDir {
    _root: tempfile::TempDir,
    path: PathBuf,
}

impl PrivateDir {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

pub(super) fn tempdir() -> io::Result<PrivateDir> {
    let root = tempfile::tempdir()?;
    let path = root.path().canonicalize()?.join("利用者 Consent");
    windows_security::create_private(&path)?;
    Ok(PrivateDir { _root: root, path })
}

pub(super) fn invalid_path() -> PathBuf {
    let mut units: Vec<_> = r"C:\bin\invalid-".encode_utf16().collect();
    units.push(0xd800);
    OsString::from_wide(&units).into()
}

pub(super) fn assert_private(root: &Path) {
    let _pin = windows_security::open_private(root).unwrap();
    for name in [".mcp-approvals.lock", "mcp-approvals.json"] {
        let file = fs::File::open(root.join(name)).unwrap();
        windows_security::validate_private_file(&file).unwrap();
    }
}

fn confirm(ledger: &ApprovalLedger, current: &McpApprovalInspection) -> ConfirmMcpApproval {
    let preview = ledger.preview(current).unwrap();
    ConfirmMcpApproval {
        preview_id: preview.id,
        scope: preview.scope,
        expected_revision: preview.source_revision,
        expected_fingerprint: preview.fingerprint,
    }
}

#[test]
fn dos_case_alias_can_revoke_a_permit_after_the_owner_drops() {
    let dir = tempdir().unwrap();
    let current = inspect(&definition());
    let original = ApprovalLedger::at_user_config_dir(dir.path().to_owned()).unwrap();
    approve(&original, &current);
    let permit = original.check(&current).unwrap();
    let pending = confirm(&original, &current);
    drop(original);
    let dos = dir.path().to_str().unwrap().strip_prefix(r"\\?\").unwrap();
    let alias =
        ApprovalLedger::at_user_config_dir(dos.replace("Consent", "CONSENT").into()).unwrap();
    alias.revoke(&current.scope).unwrap();
    assert!(permit.is_revoked());
    assert!(matches!(
        alias.approve(&pending, &current),
        Err(McpErrorKind::StalePreview)
    ));
    let reopened = ApprovalLedger::at_user_config_dir(dir.path().to_owned()).unwrap();
    assert!(matches!(
        reopened.check(&current),
        Err(McpErrorKind::NeedsApproval)
    ));
}

#[test]
fn pending_approval_does_not_transfer_to_a_replaced_directory() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config");
    let current = inspect(&definition());
    let ledger = ApprovalLedger::at_user_config_dir(path.clone()).unwrap();
    let pending = confirm(&ledger, &current);
    fs::rename(&path, dir.path().join("old")).unwrap();
    windows_security::create_private(&path).unwrap();
    assert!(ledger.approve(&pending, &current).is_err());
    assert!(!path.join("mcp-approvals.json").exists());
}

#[test]
fn unsafe_ledger_cannot_be_read_or_repaired_by_approval() {
    let dir = tempdir().unwrap();
    let ledger = ApprovalLedger::at_user_config_dir(dir.path().into()).unwrap();
    let current = inspect(&definition());
    let path = dir.path().join("mcp-approvals.json");
    approve(&ledger, &current);
    let permit = ledger.check(&current).unwrap();
    let pending = confirm(&ledger, &current);
    let contents = fs::read(&path).unwrap();
    let ordinary = dir._root.path().join("ordinary");
    fs::write(&ordinary, &contents).unwrap();
    let unsafe_file = fs::File::open(&ordinary).unwrap();
    let id = windows_security::identity(&unsafe_file).unwrap();
    assert!(windows_security::validate_private_file(&unsafe_file).is_err());
    drop(unsafe_file);
    fs::remove_file(&path).unwrap();
    fs::rename(ordinary, &path).unwrap();
    assert!(matches!(
        ledger.check(&current),
        Err(McpErrorKind::NeedsApproval)
    ));
    assert!(permit.is_revoked());
    assert!(ledger.approve(&pending, &current).is_err());
    assert!(ledger.revoke(&current.scope).is_err());
    assert_eq!(
        windows_security::identity(&fs::File::open(&path).unwrap()).unwrap(),
        id
    );
    assert_eq!(fs::read(&path).unwrap(), contents);
}

#[test]
fn hard_links_directories_and_oversize_files_are_not_repaired() {
    for kind in ["hardlink", "directory", "oversize"] {
        let dir = tempdir().unwrap();
        let ledger = ApprovalLedger::at_user_config_dir(dir.path().into()).unwrap();
        let current = inspect(&definition());
        approve(&ledger, &current);
        let path = dir.path().join("mcp-approvals.json");
        let pending = confirm(&ledger, &current);
        match kind {
            "hardlink" => fs::hard_link(&path, dir.path().join("other")).unwrap(),
            "directory" => {
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
            }
            "oversize" => {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(4 * 1024 * 1024 + 1)
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert!(matches!(
            ledger.check(&current),
            Err(McpErrorKind::NeedsApproval)
        ));
        assert!(ledger.approve(&pending, &current).is_err(), "{kind}");
        assert!(ledger.revoke(&current.scope).is_err(), "{kind}");
    }
}

#[test]
fn ledger_reparse_points_do_not_authorize_or_redirect_creation() {
    use std::os::windows::fs::{symlink_dir, symlink_file};

    let dir = tempdir().unwrap();
    let target = dir.path().join("real");
    windows_security::create_private(&target).unwrap();
    let link = dir.path().join("link");
    if let Err(error) = symlink_dir(&target, &link) {
        assert_eq!(error.raw_os_error(), Some(1314), "{error}");
        return; // Creating symbolic links requires a privilege on older Windows installations.
    }
    let current = inspect(&definition());
    let redirected = ApprovalLedger::at_user_config_dir(link.join("config")).unwrap();
    assert!(redirected.preview(&current).is_err());
    assert!(!target.join("config").exists());
    let ledger = ApprovalLedger::at_user_config_dir(target.clone()).unwrap();
    approve(&ledger, &current);
    let pending = confirm(&ledger, &current);
    let path = target.join("mcp-approvals.json");
    let backup = dir.path().join("backup");
    fs::rename(&path, &backup).unwrap();
    symlink_file(&backup, &path).unwrap();
    assert!(matches!(
        ledger.check(&current),
        Err(McpErrorKind::NeedsApproval)
    ));
    assert!(ledger.approve(&pending, &current).is_err());
    assert!(fs::symlink_metadata(path).unwrap().is_symlink());
}

#[test]
fn failed_revocation_through_an_alias_survives_reopening_the_store() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("Config");
    let original = ApprovalLedger::at_user_config_dir(path.clone()).unwrap();
    let current = inspect(&definition());
    approve(&original, &current);
    let permit = original.check(&current).unwrap();
    drop(original);
    let alias = ApprovalLedger::at_user_config_dir(dir.path().join("CONFIG")).unwrap();
    let backup = dir.path().join("saved");
    fs::rename(&path, &backup).unwrap();
    fs::write(&path, b"not a directory").unwrap();
    assert!(alias.revoke(&current.scope).is_err());
    assert!(permit.is_revoked());
    drop(alias);
    drop(permit);
    fs::remove_file(&path).unwrap();
    fs::rename(backup, &path).unwrap();
    let reopened = ApprovalLedger::at_user_config_dir(path).unwrap();
    assert!(matches!(
        reopened.check(&current),
        Err(McpErrorKind::NeedsApproval)
    ));
    approve(&reopened, &current);
    assert!(reopened.check(&current).is_ok());
}

#[test]
fn an_active_writer_cannot_be_mistaken_for_corrupt_private_json() {
    use std::{io::Write, os::windows::fs::OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let dir = tempdir().unwrap();
    let ledger = ApprovalLedger::at_user_config_dir(dir.path().into()).unwrap();
    let current = inspect(&definition());
    let mut unrelated = scope();
    unrelated.server_id = "different".into();
    ledger.revoke(&unrelated).unwrap();
    approve(&ledger, &current);
    let path = dir.path().join("mcp-approvals.json");
    let contents = fs::read(&path).unwrap();
    let pending = confirm(&ledger, &current);
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&path)
        .unwrap();
    let id = windows_security::identity(&writer).unwrap();
    writer.set_len(0).unwrap();
    writer.write_all(&contents[..1]).unwrap();
    assert!(ledger.approve(&pending, &current).is_err());
    assert!(ledger.revoke(&current.scope).is_err());
    assert_eq!(
        windows_security::identity(&fs::File::open(&path).unwrap()).unwrap(),
        id
    );
    writer.write_all(&contents[1..]).unwrap();
    drop(writer);
    assert_eq!(fs::read(&path).unwrap(), contents);
    assert!(matches!(
        ledger.check(&current),
        Err(McpErrorKind::NeedsApproval)
    ));
    approve(&ledger, &current);
    assert!(matches!(
        ledger.approved_ips(&unrelated),
        Err(McpErrorKind::NeedsApproval)
    ));
}

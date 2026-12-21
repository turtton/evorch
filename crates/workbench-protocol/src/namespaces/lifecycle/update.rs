//! Update targets and the local Prepare step of "update and restart".
//!
//! Prepare builds a whole GUI output on the core host. It never stops anything: the
//! stop that follows is the ordinary clean stop. Paths are local facts of one host and
//! reach only a verified local desktop connection.
use super::contracts::*;
use crate::{
    validation::{ValidationError, check_line},
    wire::InstanceEpoch,
};
use serde::{Deserialize, Serialize};

pub const MAX_UPDATE_PATH_BYTES: usize = 4096;
pub const MAX_UPDATE_HOLD_SECS: u32 = 3600;

/// Volume and file index on Windows, device and inode on Unix. Both
/// represent the metadata change time as Unix seconds and nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedPath {
    pub path: String,
    pub identity: FileIdentity,
}
impl PreparedPath {
    fn validate(&self, field: &'static str) -> Result<(), ValidationError> {
        absolute_path(field, &self.path)
    }
}

/// The new build's newest schema is above the running core's: its first start migrates the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaUpgrade {
    pub from: u32,
    pub to: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateTarget {
    pub id: AdminId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateTargets {
    /// Process management epoch, the same value the restart targets carry.
    pub core_epoch: InstanceEpoch,
    pub targets: Vec<UpdateTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareUpdate {
    pub target_id: AdminId,
    pub expected_core_epoch: InstanceEpoch,
    pub operation_id: AdminId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePrepared {
    pub target_id: AdminId,
    pub core_epoch: InstanceEpoch,
    /// The canonical output directory every entry below lives under.
    pub root: String,
    pub gui: PreparedPath,
    pub core: PreparedPath,
    /// The out-link that keeps the output alive. From now on the client owns it.
    pub link: Option<String>,
    pub schema_upgrade: Option<SchemaUpgrade>,
    /// How long the GUI keeps its launch guard after a failed attempt.
    pub hold_secs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum UpdateCommand {
    Prepare(PrepareUpdate),
}
impl UpdateCommand {
    pub fn action(&self) -> AdminAction {
        AdminAction::Request
    }
    pub fn operation_id(&self) -> &AdminId {
        match self {
            Self::Prepare(p) => &p.operation_id,
        }
    }
    pub fn validate(&self) -> Result<(), ValidationError> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum UpdateQuery {
    Targets,
}
impl UpdateQuery {
    pub fn action(&self) -> AdminAction {
        AdminAction::Targets
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum UpdateReply {
    Targets(UpdateTargets),
}
impl UpdateReply {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Targets(t) => items(&t.targets)?,
        }
        bounded(self)
    }
}

impl UpdatePrepared {
    pub fn validate(&self) -> Result<(), ValidationError> {
        absolute_path("update.root", &self.root)?;
        self.gui.validate("update.gui")?;
        self.core.validate("update.core")?;
        for (field, path) in [
            ("update.gui", &self.gui.path),
            ("update.core", &self.core.path),
        ] {
            if !under(&self.root, path) {
                return Err(ValidationError::Inconsistent {
                    field,
                    reason: "must be inside the output root",
                });
            }
        }
        if let Some(link) = &self.link {
            absolute_path("update.link", link)?;
            let (parent, name) = link.rsplit_once('/').unwrap_or(("", ""));
            if !self.root.starts_with('/')
                || !plain(name)
                || !plain_path(parent)
                || !parent.ends_with("/update/links")
            {
                return Err(ValidationError::Inconsistent {
                    field: "update.link",
                    reason: "must be a direct child of the update links directory",
                });
            }
        }
        if let Some(upgrade) = &self.schema_upgrade
            && upgrade.from >= upgrade.to
        {
            return Err(ValidationError::Inconsistent {
                field: "update.schema_upgrade",
                reason: "from must be lower than to",
            });
        }
        if !(1..=MAX_UPDATE_HOLD_SECS).contains(&self.hold_secs) {
            return Err(ValidationError::Inconsistent {
                field: "update.hold_secs",
                reason: "must be in 1..=3600",
            });
        }
        bounded(self)
    }
}

fn absolute_path(field: &'static str, path: &str) -> Result<(), ValidationError> {
    check_line(field, path, MAX_UPDATE_PATH_BYTES, false)?;
    if !((path.starts_with('/') && !path.starts_with("//")) || windows_disk(path)) {
        return Err(ValidationError::Inconsistent {
            field,
            reason: "must be an absolute path",
        });
    }
    Ok(())
}

// The wire carries canonical paths from one local host. Recognize both
// representations without depending on the receiver's native separators.
fn windows_disk(path: &str) -> bool {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let bytes = path.as_bytes();
    if bytes.len() < 4 || !bytes[0].is_ascii_alphabetic() || &bytes[1..3] != b":\\" {
        return false;
    }
    path[3..].split('\\').all(|name| {
        let stem = name
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        let port = stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"));
        plain(name)
            && !name.ends_with([' ', '.'])
            && !name
                .chars()
                .any(|c| c.is_control() || "/:<>\"|?*".contains(c))
            && name.encode_utf16().count() <= 255
            && !matches!(
                stem.as_str(),
                "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !port.is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
    })
}

/// Lexical containment: the core already resolved symlinks before it wrote these paths.
fn under(root: &str, path: &str) -> bool {
    if !root.starts_with('/') {
        // Both inputs passed windows_disk above. Require the exact canonical
        // prefix, including a component boundary, even on a case-sensitive volume.
        return path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('\\'));
    }
    let root = root.trim_end_matches('/');
    path.strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(plain_path_relative)
}

fn plain(component: &str) -> bool {
    !matches!(component, "" | "." | "..")
}
fn plain_path_relative(path: &str) -> bool {
    path.split('/').all(plain)
}
fn plain_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(plain_path_relative)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: &str) -> AdminId {
        AdminId::new(value).unwrap()
    }
    fn path(path: &str) -> PreparedPath {
        PreparedPath {
            path: path.into(),
            identity: FileIdentity {
                dev: 1,
                ino: 2,
                size: 3,
                ctime_sec: 4,
                ctime_nsec: 5,
            },
        }
    }
    fn prepared() -> UpdatePrepared {
        UpdatePrepared {
            target_id: id("nix"),
            core_epoch: InstanceEpoch(7),
            root: "/nix/store/out".into(),
            gui: path("/nix/store/out/bin/gui"),
            core: path("/nix/store/out/libexec/core"),
            link: Some("/home/u/.config/evorch/update/links/nix-1".into()),
            schema_upgrade: Some(SchemaUpgrade { from: 5, to: 6 }),
            hold_secs: 300,
        }
    }

    #[test]
    fn a_prepared_update_must_keep_its_entries_in_the_root_and_its_link_in_the_links_directory() {
        prepared().validate().unwrap();
        let mut value = prepared();
        value.link = None;
        value.schema_upgrade = None;
        value.validate().unwrap();

        let invalid: [fn(&mut UpdatePrepared); 15] = [
            |p| p.gui.path = "/nix/store/out/".into(),
            |p| p.gui.path = "/nix/store/out/bin/.".into(),
            |p| p.core.path = "/nix/store/out/bin/..".into(),
            |p| p.link = Some("/home/u/.config/evorch/update/links/.".into()),
            |p| p.link = Some("/home/u/.config/evorch/update/links/..".into()),
            |p| p.link = Some("/home/u/.config/evorch/update/links/".into()),
            |p| p.gui.path = "/nix/store/other/bin/gui".into(),
            |p| p.gui.path = "/nix/store/outer/bin/gui".into(),
            |p| p.core.path = "/nix/store/out/../x".into(),
            |p| p.core.path = "relative".into(),
            |p| p.root = "/nix/store/out\n".into(),
            |p| p.link = Some("/home/u/.config/evorch/update/links/a/b".into()),
            |p| p.link = Some("/home/u/other/nix-1".into()),
            |p| p.schema_upgrade = Some(SchemaUpgrade { from: 6, to: 6 }),
            |p| p.hold_secs = 3601,
        ];
        for (index, mutate) in invalid.iter().enumerate() {
            let mut value = prepared();
            mutate(&mut value);
            assert!(value.validate().is_err(), "case {index}");
        }
        let mut value = prepared();
        value.hold_secs = 0;
        assert!(value.validate().is_err());
    }

    #[test]
    fn windows_updates_use_complete_local_drive_components_and_never_unix_links() {
        let mut value = prepared();
        value.root = r"\\?\C:\更新 folder".into();
        value.gui.path = r"\\?\C:\更新 folder\bin\gui.exe".into();
        value.core.path = r"\\?\C:\更新 folder\bin\core.exe".into();
        assert!(value.validate().is_err());
        value.link = None;
        value.validate().unwrap();
        for bad in [
            r"\\?\C:\更新 folder2\core.exe",
            r"\\?\C:\更新 folder",
            r"\\?\C:\更新 folder\..\core.exe",
            r"\\?\C:\更新 folder\\core.exe",
            r"\\?\C:\更新 folder\bin\core.exe:stream",
            r"\\?\C:\更新 folder\NUL.exe",
            r"\\?\C:\更新 folder\bin.\core.exe",
            r"\\?\C:\更新 folder\bin/core.exe",
            r"\\.\C:\更新 folder\bin\core.exe",
            r"\\host\share\core.exe",
            r"\\?\UNC\host\share\core.exe",
            r"\\?\GLOBALROOT\Device\core.exe",
        ] {
            value.core.path = bad.into();
            assert!(value.validate().is_err(), "{bad}");
        }
        value.root = r"D:\out".into();
        value.gui.path = r"D:\out\gui.exe".into();
        value.core.path = r"D:\out\core.exe".into();
        value.validate().unwrap();
    }

    #[test]
    fn prepare_travels_as_a_lifecycle_command_and_targets_as_a_lifecycle_query() {
        let command: super::super::LifecycleCommand = serde_json::from_value(serde_json::json!({
            "type":"update","payload":{"type":"prepare","payload":{
                "target_id":"nix","expected_core_epoch":"2","operation_id":"op1"}}
        }))
        .unwrap();
        assert_eq!(command.action(), AdminAction::Request);
        assert_eq!(command.operation_id().as_str(), "op1");
        command.validate().unwrap();
        let query: super::super::LifecycleQuery = serde_json::from_value(serde_json::json!({
            "type":"update","payload":{"type":"targets"}
        }))
        .unwrap();
        assert_eq!(query.action(), Some(AdminAction::Targets));
        let unknown = serde_json::from_value::<super::super::LifecycleCommand>(
            serde_json::json!({"type":"update","payload":{"type":"build","payload":{}}}),
        );
        assert!(unknown.is_err());
    }

    #[test]
    fn a_prepared_update_is_a_command_result_of_the_lifecycle_namespace() {
        let result = super::super::LifecycleResult::UpdatePrepared(prepared());
        let wire = serde_json::to_value(&result).unwrap();
        assert_eq!(wire["type"], "update_prepared");
        assert_eq!(wire["payload"]["gui"]["identity"]["ctime_nsec"], 5);
        let back: super::super::LifecycleResult = serde_json::from_value(wire).unwrap();
        assert_eq!(back, result);
        back.validate().unwrap();
    }
}

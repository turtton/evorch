//! Standalone core and opt-in loopback Web delivery (ADR 0045 P7a).
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

pub const MAX_RESTART_TARGETS: usize = 32;
pub const MAX_RESTART_TARGET_ID_BYTES: usize = 64;
pub const MAX_RESTART_PATH_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RestartConfig {
    /// Fixed on acceptance. After capture this is a target, not a kill timer.
    pub timeout_secs: u64,
    /// How long the GUI keeps the launch guard after a failed update attempt.
    #[schemars(range(min = 1, max = 3600))]
    pub update_hold_secs: u64,
    /// Local files only. The ID current is reserved for the running executable.
    pub targets: BTreeMap<String, RestartTargetConfig>,
}
impl Default for RestartConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 300,
            update_hold_secs: DEFAULT_UPDATE_HOLD_SECS,
            targets: BTreeMap::new(),
        }
    }
}
pub const DEFAULT_UPDATE_HOLD_SECS: u64 = 300;
/// The one argv element that is replaced by the operation's own out-link.
pub const UPDATE_OUT_LINK_PLACEHOLDER: &str = "{out_link}";
const MAX_RESTART_ARGV_ITEMS: usize = 64;
const MAX_RESTART_ARGV_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum RestartTargetConfig {
    Fixed {
        #[schemars(
            length(min = 1, max = 4096),
            regex(pattern = r"^(?:/|(?:\\\\\?\\)?[A-Za-z]:[\\/])")
        )]
        path: PathBuf,
    },
    Command {
        /// Absolute executable followed by literal arguments. No shell or PATH lookup.
        #[schemars(length(min = 1, max = 64))]
        argv: Vec<String>,
        /// Normal relative components appended to the command's single output directory.
        #[schemars(length(min = 1, max = 4096))]
        result_suffix: PathBuf,
        /// Build/resolve only. Does not consume the safe-point waiting budget.
        #[schemars(range(min = 1, max = 3600))]
        resolve_timeout_secs: u64,
    },
    /// Build a whole GUI output and replace the running core and GUI with it.
    Update {
        /// Absolute executable followed by literal arguments. At most one element is exactly
        /// `{out_link}`; the core replaces it with a per-operation out-link path.
        #[schemars(length(min = 1, max = 64))]
        argv: Vec<String>,
        /// Normal relative components of the GUI executable under the output directory.
        #[schemars(length(min = 1, max = 4096))]
        gui_suffix: PathBuf,
        /// Normal relative components of the core executable under the output directory.
        #[schemars(length(min = 1, max = 4096))]
        core_suffix: PathBuf,
        /// Build/resolve only.
        #[schemars(range(min = 1, max = 3600))]
        resolve_timeout_secs: u64,
    },
}
impl RestartConfig {
    /// None means the startup-recorded ELF, not PATH or a re-resolved wrapper.
    pub fn target(&self, id: &str) -> Result<Option<&RestartTargetConfig>, crate::ConfigError> {
        validate_restart_target_id(id)?;
        if id == "current" {
            return Ok(None);
        }
        self.targets.get(id).map(Some).ok_or_else(|| {
            crate::save::invalid_field("core.restart.targets", "unknown restart target ID")
        })
    }
    /// Filesystem identity is checked by the launcher at the three boundaries.
    pub fn validate(&self) -> Result<(), crate::ConfigError> {
        use crate::save::invalid_field;
        if !(1..=3600).contains(&self.timeout_secs) {
            return Err(invalid_field(
                "core.restart.timeout_secs",
                "must be in 1..=3600",
            ));
        }
        if !(1..=3600).contains(&self.update_hold_secs) {
            return Err(invalid_field(
                "core.restart.update_hold_secs",
                "must be in 1..=3600",
            ));
        }
        if self.targets.len() > MAX_RESTART_TARGETS {
            return Err(invalid_field(
                "core.restart.targets",
                "at most 32 configured targets",
            ));
        }
        for (id, target) in &self.targets {
            validate_restart_target_id(id)?;
            if id == "current" {
                return Err(invalid_field(
                    "core.restart.targets.current",
                    "current is reserved for the running executable",
                ));
            }
            let field = |key: &str, reason| {
                invalid_field(&format!("core.restart.targets.{id}.{key}"), reason)
            };
            match target {
                RestartTargetConfig::Fixed { path } => {
                    if !absolute_program(path) {
                        return Err(field(
                            "path",
                            "must be a UTF-8 absolute path of at most 4096 bytes without control characters",
                        ));
                    }
                }
                RestartTargetConfig::Command {
                    argv,
                    result_suffix,
                    resolve_timeout_secs,
                } => {
                    validate_argv(argv, &field)?;
                    if !normal_relative(result_suffix) {
                        return Err(field(
                            "result_suffix",
                            "must contain only normal relative path components",
                        ));
                    }
                    if !(1..=3600).contains(resolve_timeout_secs) {
                        return Err(field("resolve_timeout_secs", "must be in 1..=3600"));
                    }
                }
                RestartTargetConfig::Update {
                    argv,
                    gui_suffix,
                    core_suffix,
                    resolve_timeout_secs,
                } => {
                    validate_argv(argv, &field)?;
                    if argv
                        .iter()
                        .filter(|arg| arg.as_str() == UPDATE_OUT_LINK_PLACEHOLDER)
                        .count()
                        > 1
                    {
                        return Err(field(
                            "argv",
                            "may contain at most one {out_link} placeholder element",
                        ));
                    }
                    for (key, suffix) in [("gui_suffix", gui_suffix), ("core_suffix", core_suffix)]
                    {
                        if !normal_relative(suffix) {
                            return Err(field(
                                key,
                                "must contain only normal relative path components",
                            ));
                        }
                    }
                    if !(1..=3600).contains(resolve_timeout_secs) {
                        return Err(field("resolve_timeout_secs", "must be in 1..=3600"));
                    }
                }
            }
        }
        Ok(())
    }
}
fn absolute_program(path: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut parts = path.components();
        if !matches!(parts.next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
            || parts.next() != Some(Component::RootDir)
            || path.file_name().is_none()
            || matches!(path.as_os_str().as_encoded_bytes().last(), Some(b'/' | b'\\'))
            || !parts.all(|p| matches!(p, Component::Normal(name) if !name.as_encoded_bytes().contains(&b':')))
        {
            return false;
        }
    }
    path.is_absolute() && path.to_str().is_some_and(valid_path_text)
}

fn normal_relative(path: &std::path::Path) -> bool {
    path.to_str().is_some_and(|s| {
        valid_path_text(s)
            && s.split(std::path::is_separator)
                .all(|c| !matches!(c, "" | "." | "..") && (!cfg!(windows) || !c.contains(':')))
            && path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
    })
}
fn validate_argv(
    argv: &[String],
    field: &dyn Fn(&str, &'static str) -> crate::ConfigError,
) -> Result<(), crate::ConfigError> {
    if argv.is_empty()
        || argv.len() > MAX_RESTART_ARGV_ITEMS
        || !absolute_program(std::path::Path::new(&argv[0]))
        || argv.iter().map(String::len).sum::<usize>() > MAX_RESTART_ARGV_BYTES
        || argv.iter().any(|arg| arg.chars().any(char::is_control))
    {
        return Err(field(
            "argv",
            "must start with an absolute executable path and contain 1..=64 arguments totaling at most 16384 bytes without control characters",
        ));
    }
    Ok(())
}
fn valid_path_text(path: &str) -> bool {
    !path.is_empty() && path.len() <= MAX_RESTART_PATH_BYTES && !path.chars().any(char::is_control)
}

pub fn validate_restart_target_id(id: &str) -> Result<(), crate::ConfigError> {
    if id.is_empty()
        || id.len() > MAX_RESTART_TARGET_ID_BYTES
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(crate::save::invalid_field(
            "core.restart.targets",
            "ID must match [A-Za-z0-9_-]{1,64}",
        ));
    }
    Ok(())
}

/// Settings-save security boundary. Invoke under the write's revision guard,
/// against the effective full candidate after applying a patch. Missing targets
/// in a full replacement count as deletion; patches preserve omitted targets.
/// Compares the entire typed catalog, including every command resolver field.
pub fn reject_restart_target_changes(
    current: &crate::Config,
    candidate: &crate::Config,
) -> Result<(), crate::ConfigError> {
    if current.core.restart.targets != candidate.core.restart.targets {
        return Err(crate::save::invalid_field(
            "core.restart.targets",
            "restart targets may only be changed in local config files",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CoreConfig {
    /// Idle grace in seconds. Web delivery disables idle shutdown entirely.
    pub idle_grace_secs: u64,
    pub restart: RestartConfig,
}
impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            idle_grace_secs: 60,
            restart: RestartConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WebConfig {
    pub enabled: bool,
    pub port: u16,
    /// Extra hosts without scheme or port, e.g. evorch.tailnet-name.ts.net.
    pub allowed_hosts: Vec<String>,
    /// Extra cross-origin frontends (scheme://host[:port]); not needed for same-origin Serve.
    pub allowed_origins: Vec<String>,
}
impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 7878,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
        }
    }
}

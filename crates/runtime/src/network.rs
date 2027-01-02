//! Process sandboxes keep network isolation; reviewed shell calls select a
//! network-enabled variant for one invocation. Web tools use a separate
//! tool-call authorization gate.

use std::path::PathBuf;
use std::sync::Arc;

use sandbox::{Sandbox, SandboxBoundary, SandboxConfig, SandboxError};

use crate::policy::ExecutionPolicy;
use crate::runtime::{SandboxFactory, WorkspaceMounts};

/// Build the default process sandbox with networking isolated. A reviewed
/// shell invocation may request a network-only variant through `Sandbox`.
pub fn build_sandbox(
    _policy: &ExecutionPolicy,
    workspace_root: PathBuf,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    let boundary = sandbox_boundary(&WorkspaceMounts::shared(workspace_root))?;
    detect(boundary)
}

/// The one place a run's boundary is assembled. The platform sandbox (bwrap mounts on Linux) and
/// the direct file-tool check are both built from its result (ADR 0033).
pub(crate) fn sandbox_boundary(mounts: &WorkspaceMounts) -> Result<SandboxBoundary, SandboxError> {
    let outputs = tools::output::output_root().map_err(|error| SandboxError::Unavailable {
        detail: format!("一時ツール出力ディレクトリを作成できません: {error}"),
    })?;
    let mut boundary = SandboxBoundary::new(mounts.workspace_root.clone()).read_only(outputs);
    for directory in &mounts.attachment_directories {
        boundary = boundary.with_thread_read_directory(directory.clone());
    }
    for path in &mounts.ro_binds {
        boundary = if let Some(identity) = mounts
            .thread_ro_identities
            .iter()
            .find(|dir| dir.path() == path)
        {
            boundary.with_thread_read_directory(identity.clone())
        } else {
            boundary.read_only(path.clone())
        };
    }
    for path in &mounts.rw_binds {
        boundary = boundary.read_write(path.clone());
    }
    if let Some(path) = &mounts.scratch {
        boundary = boundary.with_scratch(path.clone());
    }
    if let Some(allowed) = &mounts.allowed {
        boundary = boundary.with_allowed(allowed.paths.clone(), allowed.access);
    }
    if mounts.scratch_only_writes {
        boundary = boundary.scratch_only_writes();
    } else if let Some(flag) = &mounts.read_only_project {
        boundary = boundary.with_read_only_project(flag.clone());
    }
    Ok(boundary)
}

/// Assemble the identical production boundary without probing or spawning.
pub fn sandbox_boundary_for_startup(root: PathBuf) -> Result<SandboxBoundary, SandboxError> {
    sandbox_boundary(&WorkspaceMounts::shared(root))
}

fn detect(boundary: SandboxBoundary) -> Result<Arc<dyn Sandbox>, SandboxError> {
    sandbox::platform::detect(confine(
        SandboxConfig::from_boundary(boundary).allow_network(false),
    ))
}

pub(crate) struct PlatformFactory;

/// Per-run probes belong to the same core as the tools they prepare.
pub(crate) struct OwnedPlatformFactory(pub sandbox::SpawnLedger);
impl SandboxFactory for OwnedPlatformFactory {
    fn build(
        &self,
        _: &ExecutionPolicy,
        mounts: &WorkspaceMounts,
    ) -> Result<Arc<dyn Sandbox>, SandboxError> {
        sandbox::platform::detect_owned(
            confine(SandboxConfig::from_boundary(sandbox_boundary(mounts)?)),
            &self.0,
        )
    }
}

impl SandboxFactory for PlatformFactory {
    fn build(
        &self,
        _policy: &ExecutionPolicy,
        mounts: &WorkspaceMounts,
    ) -> Result<Arc<dyn Sandbox>, SandboxError> {
        detect(sandbox_boundary(mounts)?)
    }
}

/// A run that may write only to its scratch also hides the host's processes, so no
/// `/proc/<pid>/root` path leads around its read-only mounts.
fn confine(config: SandboxConfig) -> SandboxConfig {
    if config.boundary().is_scratch_only_writes() {
        config.isolate_processes()
    } else {
        config
    }
}

pub(crate) const UPLOAD_TOOL: &str = "browser_upload_file";

/// The evidence required for a Web invocation decision, independent of tool policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebCallReview {
    Fetch,
    Navigate,
    Upload,
}

/// Authorization outcome for one network-capable tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkAccessDecision {
    Allow,
    Ask { reason: String },
    Review(WebCallReview),
    Deny { reason: String },
}

/// Decide a Web tool call using the role allowlist and per-tool policy.
/// `enabled` is a global deny ceiling, never a grant. Classify per-call
/// review separately from policy `Ask`, which requires independent consent.
pub fn judge_web_network_access(
    role: &agents::RoleCapabilities,
    role_name: &str,
    tool: &str,
    per_tool: sandbox::PolicyDecision,
    enabled: bool,
) -> NetworkAccessDecision {
    match role.check_tool(role_name, tool) {
        agents::CapabilityDecision::Allowed => {}
        agents::CapabilityDecision::Denied { reason, .. } => {
            return NetworkAccessDecision::Deny { reason };
        }
    }
    if !enabled {
        return NetworkAccessDecision::Deny {
            reason: "Web tools are disabled".into(),
        };
    }
    match per_tool {
        sandbox::PolicyDecision::Deny => NetworkAccessDecision::Deny {
            reason: format!("tool '{tool}' is denied by policy"),
        },
        sandbox::PolicyDecision::Ask => NetworkAccessDecision::Ask {
            reason: format!("tool '{tool}' requires review"),
        },
        sandbox::PolicyDecision::AutoAllow => match tool {
            "web_fetch" => NetworkAccessDecision::Review(WebCallReview::Fetch),
            "browser_navigate" => NetworkAccessDecision::Review(WebCallReview::Navigate),
            UPLOAD_TOOL => NetworkAccessDecision::Review(WebCallReview::Upload),
            _ => NetworkAccessDecision::Allow,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use agents::Role;
    use sandbox::PolicyDecision;

    // Given: a run's mounts / When: assembling its boundary / Then: the output store,
    // extra binds, allowed directories, scratch and project root are all listed for
    // bwrap and file tools
    #[test]
    fn run_boundary_lists_every_mount_with_its_access() {
        let mounts = WorkspaceMounts {
            workspace_root: PathBuf::from("/project"),
            ro_binds: vec![PathBuf::from("/opt/reference")],
            thread_ro_identities: Vec::new(),
            attachment_directories: Vec::new(),
            rw_binds: vec![PathBuf::from("/opt/shared")],
            scratch: Some(PathBuf::from("/var/tmp/evo-test/thread-1")),
            allowed: Some(sandbox::AllowedRegions {
                paths: sandbox::LivePaths::new(vec![PathBuf::from("/srv/allowed")]),
                access: sandbox::PathAccess::ReadOnly,
            }),
            scratch_only_writes: false,
            read_only_project: None,
        };
        let boundary = sandbox_boundary(&mounts).unwrap();
        let regions = boundary.regions();
        let outputs = tools::output::output_root().unwrap();
        for (path, access) in [
            (outputs.as_path(), sandbox::PathAccess::ReadOnly),
            (Path::new("/opt/reference"), sandbox::PathAccess::ReadOnly),
            (Path::new("/bin"), sandbox::PathAccess::ReadOnly),
            (Path::new("/opt/shared"), sandbox::PathAccess::ReadWrite),
            (
                Path::new("/var/tmp/evo-test/thread-1"),
                sandbox::PathAccess::ReadWrite,
            ),
            (Path::new("/srv/allowed"), sandbox::PathAccess::ReadOnly),
            (Path::new("/project"), sandbox::PathAccess::ReadWrite),
        ] {
            assert!(
                regions
                    .iter()
                    .any(|region| region.path == path && region.access == Some(access)),
                "{}",
                path.display()
            );
        }
        assert_eq!(
            SandboxConfig::from_boundary(boundary).boundary().regions(),
            regions
        );
    }

    #[test]
    fn only_url_loading_and_upload_tools_require_call_review() {
        assert_eq!(agents::BROWSER_TOOLS, tools::BROWSER_TOOL_NAMES);
        let role = Role::WebResearcher.capabilities();
        for tool in ["web_search", "web_fetch"]
            .into_iter()
            .chain(agents::BROWSER_TOOLS)
        {
            let decision = judge_web_network_access(
                &role,
                "WebResearcher",
                tool,
                PolicyDecision::AutoAllow,
                true,
            );
            if matches!(tool, "web_fetch" | "browser_navigate" | UPLOAD_TOOL) {
                assert!(
                    matches!(decision, NetworkAccessDecision::Review(_)),
                    "{tool}"
                );
            } else {
                assert_eq!(decision, NetworkAccessDecision::Allow, "{tool}");
            }
        }
    }

    #[test]
    fn role_and_global_ceiling_deny_before_tool_policy() {
        let role = Role::Worker.capabilities();
        assert!(matches!(
            judge_web_network_access(
                &role,
                "Worker",
                "web_search",
                PolicyDecision::AutoAllow,
                true
            ),
            NetworkAccessDecision::Deny { .. },
        ));
        let role = Role::WebResearcher.capabilities();
        assert!(matches!(
            judge_web_network_access(
                &role,
                "WebResearcher",
                "web_search",
                PolicyDecision::AutoAllow,
                false
            ),
            NetworkAccessDecision::Deny { .. },
        ));
        assert!(matches!(
            judge_web_network_access(
                &role,
                "WebResearcher",
                "web_search",
                PolicyDecision::Deny,
                true
            ),
            NetworkAccessDecision::Deny { .. },
        ));
    }
}

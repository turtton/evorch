use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use sandbox::pinned::{ResolvedRegions, TargetSelection};
use sandbox::{PathAccess, SandboxBoundary};

use super::ToolExecutor;
use crate::file_scope::{
    AuthorizedFileTargets, FileScope, open_pass_through_selected, open_selected,
};
use crate::tools::browser::{UploadRequest, upload_boundary_denial};
use crate::tools::file_access::{JUSTIFICATION, SANDBOX_ACCESS};
use crate::tools::shell_escalation::FileAccessRequest;
use crate::untrusted::{self, ProjectWrites};
use crate::{Permissions, ToolError, ToolExecutionContext, ToolResult};

impl ToolExecutor {
    /// The project of the file boundary, when a live flag governs its writes.
    pub(super) fn project_writes(&self) -> Option<ProjectWrites> {
        let boundary = self
            .file_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let boundary = boundary.as_ref()?;
        Some(ProjectWrites {
            root: boundary.workspace_root().to_path_buf(),
            read_only: boundary.read_only_project_flag()?.clone(),
        })
    }

    /// The project root, while it is not approved.
    fn unapproved_root(&self) -> Option<PathBuf> {
        self.project_writes()
            .filter(|project| project.read_only.get())
            .map(|project| project.root)
    }

    /// Constrain direct filesystem tools to an existing workspace directory.
    ///
    /// This is opt-in: ordinary executors retain their existing access policy.
    /// Process tools still require an OS sandbox; this guard restricts their cwd,
    /// not the commands they run. Callers must prevent concurrent untrusted
    /// processes from changing filesystem links during direct tool execution.
    pub fn set_workspace_boundary(&self, root: PathBuf) -> Result<(), ToolError> {
        let root = root.canonicalize().map_err(io_error)?;
        if !root.is_dir() {
            return Err(ToolError::InvalidArgs {
                detail: "workspace boundary must be a directory".into(),
            });
        }
        *self
            .workspace_boundary
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(root);
        Ok(())
    }

    /// Confine this executor, and every fork of it, to its sandbox: a call whose
    /// `sandbox_access` is not `isolated` (shell, or a file tool's `unsandboxed`) is denied
    /// before any review or approval, and no escalation gate can be set afterwards.
    pub fn deny_host_access(&self) {
        self.host_access_denied
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *self
            .file_escalation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub(super) fn validate_workspace_args(
        &self,
        name: &str,
        args: &serde_json::Value,
        permissions: Permissions,
    ) -> Result<(), ToolError> {
        if self
            .host_access_denied
            .load(std::sync::atomic::Ordering::SeqCst)
            && args
                .get(SANDBOX_ACCESS)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|access| access != "isolated")
        {
            return Err(ToolError::ExecutionDenied {
                tool_name: name.into(),
                reason: "this run is confined to its own scratch: only sandbox_access \"isolated\" is available, and nothing outside the sandbox boundary is read or run, with or without review".into(),
                guidance: None,
            });
        }
        if (name == "shell" || is_file_tool(name))
            && let Some(access) = args.get(SANDBOX_ACCESS).and_then(serde_json::Value::as_str)
            && access != "isolated"
            && let Some(root) = self.unapproved_root()
        {
            return Err(ToolError::ExecutionDenied {
                tool_name: name.into(),
                reason: untrusted::escalation(access, &root),
                guidance: None,
            });
        }
        let boundary = self
            .workspace_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(root) = boundary.as_ref() else {
            return Ok(());
        };
        let deny = || ToolError::ExecutionDenied {
            tool_name: name.into(),
            reason: "benchmark tool access must stay inside the recorded workspace".into(),
            guidance: None,
        };
        let paths: Vec<PathBuf> = match name {
            "shell" | "git_diff" => args
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
                .into_iter()
                .collect(),
            _ if is_file_tool(name) => self
                .file_targets(name, args)
                .map_err(|_| deny())?
                .into_iter()
                .map(|(path, _)| path)
                .collect(),
            _ if permissions.fs_read || permissions.fs_write || permissions.process_spawn => {
                return Err(deny());
            }
            _ => return Ok(()),
        };
        // An apply_patch input that does not parse names no path; the tool
        // rejects it with the same parser before touching any file.
        if paths.is_empty() && name != apply_patch::tool_contract::NAME {
            return Err(deny());
        }
        for path in &paths {
            // Avoid resolving a missing path through lexical parent traversal.
            // Absolute paths are supported only within the frozen workspace.
            if !path.is_absolute()
                || path.components().any(|part| part == Component::ParentDir)
                || !path.starts_with(root)
                || !existing_ancestor_is_inside(path, root)?
                || (is_file_tool(name)
                    && !canonical_entry_location(path).is_some_and(|entry| entry.starts_with(root)))
                || std::fs::metadata(path)
                    .is_ok_and(|metadata| !metadata.is_file() && !metadata.is_dir())
            {
                return Err(deny());
            }
        }
        Ok(())
    }

    /// Publish newly produced artifacts inside this trial before any result is
    /// sent. Already published references and ordinary outputs are never changed.
    pub(super) fn isolate_output_artifact(&self, result: &mut ToolResult) -> Result<(), ToolError> {
        let boundary = self
            .workspace_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        isolate_output_artifact_at(boundary.as_deref(), result)
    }

    /// The workspace boundary as it is now, for work that outlives the borrow.
    pub(super) fn workspace_boundary_root(&self) -> Option<PathBuf> {
        self.workspace_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Publish a result's output artifact inside `root`, when there is a workspace boundary.
pub(super) fn isolate_output_artifact_at(
    root: Option<&Path>,
    result: &mut ToolResult,
) -> Result<(), ToolError> {
    let Some(root) = root else {
        return Ok(());
    };
    let Some(original) = result
        .detail
        .as_ref()
        .and_then(|detail| detail.get("output_artifact"))
        .and_then(|artifact| artifact.get("path"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(());
    };
    let source = Path::new(&original).canonicalize().map_err(io_error)?;
    let shared = crate::output::output_root()
        .map_err(io_error)?
        .canonicalize()
        .map_err(io_error)?;
    if !source.starts_with(&shared) {
        return Err(ToolError::InvalidArgs {
            detail: "output artifact is outside the tool output store".into(),
        });
    }
    let destination = publish_artifact(&shared, &source, root)?;
    let path = destination.to_string_lossy().into_owned();
    result.content = result.content.replace(&original, &path);
    if let Some(artifact) = result
        .detail
        .as_mut()
        .and_then(|detail| detail.get_mut("output_artifact"))
        .and_then(serde_json::Value::as_object_mut)
    {
        artifact.insert("path".into(), serde_json::Value::String(path));
    }
    Ok(())
}

impl ToolExecutor {
    /// Confine read / grep / write / edit to the paths `boundary` mounts for the
    /// shell (ADR 0033). Paths outside need a reviewed `sandbox_access: "unsandboxed"`.
    /// Regions are listed again on every call, so allowed directories declared later apply.
    pub fn set_file_boundary(&self, boundary: &SandboxBoundary) {
        *self
            .file_boundary
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(boundary.clone());
    }

    /// Runs before the tool, so a denial never reads or returns file content.
    /// Only the path boundary is lifted here; role capabilities and the
    /// approval policy are enforced independently of this check.
    ///
    /// On success the returned scope names, for every path the call touches,
    /// the region root and names the tool has to open (see [`FileScope`]).
    pub(super) async fn enforce_file_boundary(
        &self,
        ctx: &ToolExecutionContext,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<FileScope, ToolError> {
        let deny = |reason: String| ToolError::ExecutionDenied {
            tool_name: name.into(),
            reason,
            guidance: None,
        };
        if name == "browser_upload_file" {
            let request = UploadRequest::parse(args).map_err(deny)?;
            let reviewed = ctx
                .browser_upload_approval
                .as_ref()
                .map(|approval| approval.locations(&ctx.run_id, ctx.call_id.as_deref(), &request))
                .transpose()
                .map_err(deny)?;
            return self
                .enforce_upload_boundary(&request, reviewed)
                .map_err(deny);
        }
        if name == crate::lsp::NAME {
            return self.enforce_diagnostics_boundary(name, args).map_err(deny);
        }
        if !is_file_tool(name) {
            return Ok(FileScope::Unrestricted);
        }
        let unsandboxed =
            args.get(SANDBOX_ACCESS).and_then(serde_json::Value::as_str) == Some("unsandboxed");
        let workspace = self
            .workspace_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(root) = workspace {
            if unsandboxed {
                return Err(deny(
                    "benchmark file tools cannot leave the recorded workspace".into(),
                ));
            }
            let targets = self.file_boundary_targets(name, args).map_err(deny)?;
            // The inputs were checked against the recorded root. From here on the
            // root stays that very path: it is not resolved a second time, so a
            // link put in its place now cannot choose another workspace.
            crate::file_scope::before_selection();
            let mut bound = Vec::new();
            for (path, _, entry, location) in
                resolve_targets(targets).map_err(|path| deny(unresolvable_denial(&path)))?
            {
                let selection =
                    TargetSelection::select_within(&root, PathAccess::ReadWrite, &location)
                        .ok_or_else(|| {
                            deny(
                                "benchmark tool access must stay inside the recorded workspace"
                                    .into(),
                            )
                        })?;
                bound.push((path, entry, selection));
            }
            return Ok(FileScope::Bounded(AuthorizedFileTargets::new(
                bound,
                ResolvedRegions::single(&root, PathAccess::ReadWrite),
            )));
        }
        let Some((snapshot, root)) = self
            .file_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|boundary| (boundary.snapshot(), boundary.workspace_root().to_path_buf()))
        else {
            return Ok(FileScope::Unrestricted);
        };
        let targets = self.file_boundary_targets(name, args).map_err(deny)?;
        let write = targets.iter().any(|(_, write, _)| *write);
        // An unresolvable path never reaches a reviewer: the approval could not
        // be bound to a location that does not exist yet as one.
        let resolved = resolve_targets(targets).map_err(|path| deny(unresolvable_denial(&path)))?;
        // A missing project root leaves no region to hold its read-only access, so
        // a writable region above it would create it again.
        if snapshot.read_only_project()
            && snapshot.missing_required().contains(&root)
            && let Some((_, _, _, location)) = resolved.iter().find(|(path, write, _, location)| {
                *write && (under_root(path, &root) || under_root(location, &root))
            })
        {
            return Err(deny(untrusted::read_only(location, &root)));
        }
        // The snapshot resolved each region once for this call: every target
        // below, and any location a tool judges later, is selected from its roots.
        let regions = ResolvedRegions::from_snapshot(&snapshot);
        let mut outside = Vec::new();
        let mut violation = None;
        let mut bound = Vec::with_capacity(resolved.len());
        for (path, write, entry, location) in resolved {
            let selection = regions
                .select(&location)
                .ok_or_else(|| deny(unresolvable_denial(&path)))?;
            let placement = selection.access();
            bound.push((path, entry, selection));
            let allowed = match placement {
                Some(PathAccess::ReadWrite) => true,
                Some(PathAccess::ReadOnly) => !write,
                None => false,
            };
            if allowed {
                continue;
            }
            if violation.is_none() {
                violation = Some((location.clone(), placement.is_some()));
            }
            if !outside.contains(&location) {
                outside.push(location);
            }
        }
        // unsandboxed only lifts the path boundary, so a call that stays
        // inside it has nothing to review and runs as if isolated.
        let Some((path, read_only)) = violation else {
            return Ok(FileScope::Bounded(AuthorizedFileTargets::new(
                bound, regions,
            )));
        };
        if !unsandboxed {
            return Err(deny(
                if self
                    .host_access_denied
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    confined_denial(&path, read_only)
                } else if let Some(root) = self.unapproved_root() {
                    if under_root(&path, &root) {
                        untrusted::read_only(&path, &root)
                    } else {
                        untrusted::outside(&denial_problem(&path, read_only), &root)
                    }
                } else {
                    boundary_denial(&path, read_only, name != apply_patch::tool_contract::NAME)
                },
            ));
        }
        let justification = args
            .get(JUSTIFICATION)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if justification.trim().is_empty() {
            return Err(deny(
                "file access escalation denied: justification is required".into(),
            ));
        }
        let gate = self
            .file_escalation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(gate) = gate else {
            return Err(deny(
                "file access escalation denied: no escalation gate configured".into(),
            ));
        };
        let request = FileAccessRequest {
            tool: name.to_owned(),
            paths: outside,
            write,
            justification: justification.to_owned(),
            change: requested_change(name, args),
            read_range: (name == "read")
                .then(|| crate::tools::read::ReadRange::applied(args))
                .flatten(),
            search: requested_search(name, args),
        };
        if let Some(root) = self.unapproved_root() {
            return Err(deny(untrusted::escalation("unsandboxed", &root)));
        }
        let decision = gate.decide_file_access(ctx, &request).await;
        use crate::tools::shell_escalation::EscalationDecision;
        match decision {
            EscalationDecision::Approve | EscalationDecision::ApproveWithoutSandbox => {
                // The project may have been revoked while the review ran.
                if let Some(root) = self.unapproved_root() {
                    return Err(deny(untrusted::recheck(&root)));
                }
                Ok(FileScope::Bounded(AuthorizedFileTargets::new(
                    bound, regions,
                )))
            }
            EscalationDecision::Shutdown(shutdown) => Err(shutdown.into()),
            decision @ (EscalationDecision::Deny { .. } | EscalationDecision::Suspended { .. }) => {
                let (reason, guidance) = decision.denial().expect("denial");
                let reason = if reason.starts_with("file access escalation") {
                    reason.to_owned()
                } else {
                    format!("file access escalation denied: {reason}")
                };
                Err(ToolError::ExecutionDenied {
                    tool_name: name.into(),
                    reason,
                    guidance: Some(guidance),
                })
            }
        }
    }
}

impl ToolExecutor {
    /// The file `lsp_diagnostics` hands to its language server is read by the
    /// core: only a file this run's boundary may read is selected, as one
    /// read-only referent, and the tool opens that selection.
    ///
    /// The boundary itself is the one every direct file tool uses. Nothing is
    /// lifted for this tool: there is no reviewed `sandbox_access` retry for it,
    /// and a benchmark run (which already refuses the tool before this point)
    /// stays refused here too.
    fn enforce_diagnostics_boundary(
        &self,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<FileScope, String> {
        if self
            .workspace_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return Err("benchmark tool access must stay inside the recorded workspace".into());
        }
        let Some(snapshot) = self
            .file_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(SandboxBoundary::snapshot)
        else {
            return Ok(FileScope::Unrestricted);
        };
        let targets = self.file_boundary_targets(name, args)?;
        let resolved = resolve_targets(targets).map_err(|path| unresolvable_denial(&path))?;
        let regions = ResolvedRegions::from_snapshot(&snapshot);
        let mut bound = Vec::with_capacity(resolved.len());
        for (path, _, entry, location) in resolved {
            let selection = regions
                .select(&location)
                .ok_or_else(|| unresolvable_denial(&path))?;
            if selection.access().is_none() {
                return Err(format!(
                    "{} is outside the sandbox boundary (the project root and this thread's $TMPDIR, plus read-only system, tool output and Cargo/rustup cache paths), so its content is neither read nor handed to a language server. If the location is needed, ask the user to register it as an allowed directory of the project.",
                    location.display()
                ));
            }
            bound.push((path, entry, selection));
        }
        Ok(FileScope::Bounded(AuthorizedFileTargets::new(
            bound, regions,
        )))
    }

    /// Uploads hand host files to Chromium, which sends them where the page
    /// asks. They are limited to what the run's sandbox may read, with no
    /// reviewed escape and no upload at all from an executor without a boundary.
    pub(super) fn enforce_upload_boundary(
        &self,
        request: &UploadRequest,
        reviewed: Option<&[PathBuf]>,
    ) -> Result<FileScope, String> {
        let Some(snapshot) = self
            .file_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(SandboxBoundary::snapshot)
        else {
            return Err(
                "browser_upload_file needs the run's sandbox boundary, and this run has none"
                    .into(),
            );
        };
        let regions = ResolvedRegions::from_snapshot(&snapshot);
        let mut targets = Vec::with_capacity(request.paths.len());
        for (index, path) in request.paths.iter().map(Path::new).enumerate() {
            let location = if let Some(reviewed) = reviewed {
                reviewed.get(index).cloned()
            } else if path.is_absolute()
                && !path.components().any(|part| part == Component::ParentDir)
            {
                path.canonicalize().ok()
            } else {
                None
            };
            let selected = location
                .as_deref()
                .and_then(|location| regions.select(location))
                .filter(|selection| {
                    matches!(
                        selection.access(),
                        Some(PathAccess::ReadOnly | PathAccess::ReadWrite)
                    )
                })
                .ok_or_else(|| upload_boundary_denial(location.as_deref().unwrap_or(path)))?;
            targets.push((path.to_owned(), false, selected));
        }
        let scope = FileScope::Bounded(
            AuthorizedFileTargets::new(targets, regions).for_upload(self.file_boundary.clone()),
        );
        #[cfg(test)]
        let scope = if let Some(base) = &self.upload_base {
            scope.with_upload_base(base.clone())
        } else {
            scope
        };
        Ok(scope)
    }
}

fn file_path_keys(name: &str) -> &'static [&'static str] {
    match name {
        "read" | "write" | "edit" | "grep" | "code_symbols" => &["path"],
        _ => &[],
    }
}

/// Tools whose arguments name the files they read or write directly, without
/// an OS sandbox around them.
fn is_file_tool(name: &str) -> bool {
    name == apply_patch::tool_contract::NAME || !file_path_keys(name).is_empty()
}

impl ToolExecutor {
    /// Entry writes and referent accesses are distinct: remove_file unlinks the
    /// final component, whereas apply_patch writes through a final symlink.
    fn file_boundary_targets(
        &self,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<Vec<(PathBuf, bool, bool)>, String> {
        let targets = self.file_targets(name, args)?;
        if name != apply_patch::tool_contract::NAME {
            return Ok(targets
                .into_iter()
                .flat_map(|(path, write)| {
                    let mut accesses = vec![(path.clone(), write, false)];
                    if write {
                        accesses.push((path, true, true));
                    }
                    accesses
                })
                .collect());
        }
        let input = args
            .get("input")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let kinds = apply_patch::targets_raw(input).unwrap_or_default();
        Ok(targets
            .into_iter()
            .zip(kinds)
            .flat_map(|((path, _), (_, kind))| {
                let writes_content = matches!(
                    kind,
                    apply_patch::TargetKind::Add
                        | apply_patch::TargetKind::Update
                        | apply_patch::TargetKind::MoveDest
                );
                [(path.clone(), true, true), (path, writes_content, false)]
            })
            .collect())
    }

    /// Every path a direct file tool names in `args`, with whether the tool
    /// writes there. Other tools name none.
    ///
    /// apply_patch writes to every path of the patch: added, updated and
    /// deleted files and both ends of a move. Relative paths are resolved
    /// against this run's workspace and normalized as
    /// [`apply_patch::targets`] does, so the boundary checks the very paths the
    /// tool writes; without a workspace they stay relative and no boundary
    /// admits them. Unlike `targets`, a `..` is kept for [`canonical_location`]
    /// to refuse. A patch that does not parse names no path, and the tool then
    /// rejects it with the same parser before touching any file.
    ///
    /// # Errors
    /// A named path that exists but is neither a regular file nor a directory,
    /// such as a FIFO a host-side read would block on.
    pub(super) fn file_targets(
        &self,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<Vec<(PathBuf, bool)>, String> {
        let targets: Vec<(PathBuf, bool)> = if name == apply_patch::tool_contract::NAME {
            let input = args
                .get("input")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let Ok(raw) = apply_patch::targets_raw(input) else {
                return Ok(Vec::new());
            };
            let root = self.default_cwd();
            raw.into_iter()
                .map(|(path, _)| {
                    let path = match &root {
                        Some(root) => root.join(path),
                        None => path,
                    };
                    (path.components().collect(), true)
                })
                .collect()
        } else {
            let write = matches!(name, "write" | "edit");
            // lsp_diagnostics is no file tool for the benchmark's workspace check
            // (it stays refused there), but under a file boundary its path is
            // judged like a read.
            let keys = if name == crate::lsp::NAME {
                &["path"][..]
            } else {
                file_path_keys(name)
            };
            keys.iter()
                .filter_map(|key| args.get(*key).and_then(serde_json::Value::as_str))
                .map(|path| (PathBuf::from(path), write))
                .collect()
        };
        if let Some((path, _)) = targets.iter().find(|(path, _)| {
            std::fs::metadata(path).is_ok_and(|metadata| !metadata.is_file() && !metadata.is_dir())
        }) {
            return Err(format!(
                "{} is not a regular file or directory",
                path.display()
            ));
        }
        Ok(targets)
    }
}

/// The canonical host path, or `None` when it cannot be placed safely: a
/// relative path, any `..`, a dangling link, or an unresolvable ancestor.
fn canonical_location(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    let mut missing = Vec::new();
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(mut resolved) => {
                resolved.extend(missing.iter().rev());
                return Some(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(ancestor).is_ok() {
                    return None;
                }
                missing.push(ancestor.file_name()?.to_owned());
            }
            Err(_) => return None,
        }
    }
    None
}

/// Resolve ancestors but not the directory entry changed by unlink/rename.
fn canonical_entry_location(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    Some(canonical_location(path.parent()?)?.join(path.file_name()?))
}

/// Copies the stored output at `source` (inside `shared`) into the trial's
/// `.benchmark-tool-output` directory below `root`, and returns the copy's path.
///
/// Both ends are opened from their region roots without following a link, so a
/// name replaced after the checks cannot make the copy read or write elsewhere.
/// A partial copy is removed; the caller changes nothing it reports until this
/// has returned.
fn publish_artifact(shared: &Path, source: &Path, root: &Path) -> Result<PathBuf, ToolError> {
    use sandbox::pinned::{
        TargetKind, create_child_file, open_or_create_child_directory, remove_child_file,
    };

    const DIRECTORY: &str = ".benchmark-tool-output";
    // Both roots are already canonical here (the store was just resolved, the
    // workspace was recorded), and neither is resolved again.
    let not_below = || ToolError::InvalidArgs {
        detail: "output artifact location is not below its root".into(),
    };
    let from = TargetSelection::select_within(shared, PathAccess::ReadOnly, source)
        .ok_or_else(not_below)?;
    let input = open_selected(&from).map_err(io_error)?;
    if input.kind() != TargetKind::File {
        return Err(ToolError::InvalidArgs {
            detail: "output artifact is not a regular file".into(),
        });
    }
    let mut input = input.into_file();
    let into =
        TargetSelection::select_within(root, PathAccess::ReadWrite, root).ok_or_else(not_below)?;
    let workspace = open_pass_through_selected(&into).map_err(io_error)?;
    let directory =
        open_or_create_child_directory(&workspace, OsStr::new(DIRECTORY)).map_err(io_error)?;
    let name = format!("{}.log", uuid::Uuid::new_v4());
    let permissions = input.metadata().map_err(io_error)?.permissions();
    let mut output =
        create_child_file(&directory, OsStr::new(&name), &permissions).map_err(io_error)?;
    if let Err(error) = std::io::copy(&mut input, &mut output) {
        let _ = remove_child_file(&directory, OsStr::new(&name));
        return Err(io_error(error));
    }
    Ok(root.join(DIRECTORY).join(name))
}

/// Resolves every target to its canonical location, or names the first that
/// cannot be placed safely.
fn resolve_targets(
    targets: Vec<(PathBuf, bool, bool)>,
) -> Result<Vec<(PathBuf, bool, bool, PathBuf)>, PathBuf> {
    targets
        .into_iter()
        .map(|(path, write, entry)| {
            let location = if entry {
                canonical_entry_location(&path)
            } else {
                canonical_location(&path)
            };
            match location {
                Some(location) => Ok((path, write, entry, location)),
                None => Err(path),
            }
        })
        .collect()
}

/// Why no review is offered for a path: there is no safe place to bind it to.
fn unresolvable_denial(path: &Path) -> String {
    format!(
        "{} is outside the sandbox boundary: it cannot be resolved to one safe location (it is relative, contains `..`, is a dangling symlink, or has an ancestor that does not resolve), so the file to access cannot be fixed and no review can be requested for it. Nothing was changed or read. Specify the path again with every symlink already resolved: an absolute path without `..` to an existing file, or to a new file inside an existing directory. If the location is needed repeatedly, ask the user to register it as an allowed directory of the project.",
        path.display()
    )
}

fn read_only_problem(path: &Path) -> String {
    format!(
        "{} is read-only for file tools inside the sandbox boundary",
        path.display()
    )
}

/// A run confined to its own scratch has no reviewed retry to suggest.
fn confined_denial(path: &Path, read_only: bool) -> String {
    if read_only {
        format!(
            "{}. Nothing was changed: this run writes only in its own scratch ($TMPDIR).",
            read_only_problem(path)
        )
    } else {
        format!(
            "{} is outside the sandbox boundary, and this run cannot read or write outside it, with or without review.",
            path.display()
        )
    }
}

/// Whether `path` lies in the project at `root`, which may itself be missing.
fn under_root(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
        || canonical_location(root).is_some_and(|canonical| path.starts_with(canonical))
}

fn denial_problem(path: &Path, read_only: bool) -> String {
    if read_only {
        read_only_problem(path)
    } else {
        format!(
            "{} is outside the sandbox boundary (the project root and this thread's $TMPDIR, plus read-only system, tool output and Cargo/rustup cache paths)",
            path.display()
        )
    }
}

/// Why a direct file tool may not touch `path`, and what to do about it.
/// `escalation` names the reviewed `sandbox_access` retry only for tools that
/// accept it; apply_patch does not, so its denial never suggests one.
fn boundary_denial(path: &Path, read_only: bool, escalation: bool) -> String {
    let problem = denial_problem(path, read_only);
    if !escalation {
        return format!(
            "{problem}. Nothing was changed: apply_patch only writes where the sandbox boundary lets file tools write. If the location is needed, ask the user to register it as an allowed directory of the project."
        );
    }
    format!(
        "{problem}. To access it once, retry with sandbox_access: \"unsandboxed\" and a justification for review. If the location is needed repeatedly, ask the user to register it as an allowed directory of the project."
    )
}

/// Bytes of write content, of an edit call's old/new texts together, or of an
/// apply_patch input, shown to the reviewer.
const MAX_CHANGE_BYTES: usize = 4000;

/// Bytes of a grep pattern or a code_symbols name shown to the reviewer.
const MAX_SEARCH_BYTES: usize = 4000;

/// What a search tool looks for besides its path. A missing code_symbols name
/// stays a visible null: that call outlines the file instead of searching it.
fn requested_search(name: &str, args: &serde_json::Value) -> Option<serde_json::Value> {
    let shown = |key: &str| {
        args.get(key)
            .and_then(serde_json::Value::as_str)
            .map(|text| bounded(text, MAX_SEARCH_BYTES))
    };
    match name {
        "grep" => Some(serde_json::json!({ "pattern": shown("pattern") })),
        "code_symbols" => Some(serde_json::json!({ "name": shown("name") })),
        _ => None,
    }
}

fn requested_change(name: &str, args: &serde_json::Value) -> Option<String> {
    match name {
        "write" => args
            .get("content")?
            .as_str()
            .map(|content| bounded(content, MAX_CHANGE_BYTES)),
        "edit" => edit_change(args),
        "apply_patch" => args
            .get("input")?
            .as_str()
            .map(|patch| bounded(patch, MAX_CHANGE_BYTES)),
        _ => None,
    }
}

/// What an edit approval covers. Only the old/new texts are cut, so a long
/// text can never hide a later edit, its index or whether it replaces one
/// match or all of them; the labels grow with the number of edits instead.
fn edit_change(args: &serde_json::Value) -> Option<String> {
    let (edits, indexed) = match args.get("edits").and_then(serde_json::Value::as_array) {
        Some(edits) => (edits.as_slice(), true),
        None => (std::slice::from_ref(args), false),
    };
    let mut texts = Vec::with_capacity(edits.len());
    for edit in edits {
        let text = |key: &str| edit.get(key)?.as_str();
        texts.push([text("old_string")?, text("new_string")?]);
    }
    let cap = crate::output::shared_cap(
        texts.iter().flatten().map(|text| text.len()).collect(),
        MAX_CHANGE_BYTES,
    );
    let mut parts = Vec::with_capacity(edits.len() + 1);
    if indexed {
        parts.push(format!("edits: {}", edits.len()));
    }
    for (index, (edit, [old, new])) in edits.iter().zip(&texts).enumerate() {
        let label = if indexed {
            format!("edits[{index}].")
        } else {
            String::new()
        };
        let replace_all =
            edit.get("replace_all").and_then(serde_json::Value::as_bool) == Some(true);
        parts.push(format!(
            "{label}replace_all: {replace_all}\n{label}old_string:\n{}\n{label}new_string:\n{}",
            bounded(old, cap),
            bounded(new, cap)
        ));
    }
    Some(parts.join("\n"))
}

fn bounded(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[{} more bytes]", &text[..end], text.len() - end)
}

fn existing_ancestor_is_inside(path: &Path, root: &Path) -> Result<bool, ToolError> {
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(resolved) => return Ok(resolved.starts_with(root)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A dangling link must not be treated as a new file.
                if std::fs::symlink_metadata(ancestor).is_ok() {
                    return Ok(false);
                }
            }
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(false)
}

fn io_error(error: std::io::Error) -> ToolError {
    ToolError::Io {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod apply_patch_tests {
    use std::sync::Arc;

    use super::*;

    fn executor(cwd: Option<&Path>) -> ToolExecutor {
        let executor = ToolExecutor::new(Arc::new(event_bus::EventBus::new(4)));
        if let Some(cwd) = cwd {
            executor.set_default_cwd(cwd.to_path_buf());
        }
        executor
    }

    // The reviewer sees a bounded patch, like a long write content.
    #[test]
    fn requested_change_bounds_the_patch_text() {
        let patch = format!("*** Begin Patch\n*** Add File: a\n+{}", "x".repeat(10_000));
        let change =
            requested_change("apply_patch", &serde_json::json!({ "input": patch })).unwrap();
        assert!(change.starts_with("*** Begin Patch\n*** Add File: a\n+x"));
        assert!(
            change.ends_with(&format!("…[{} more bytes]", patch.len() - MAX_CHANGE_BYTES)),
            "{change}"
        );
        let short = "*** Begin Patch\n*** Delete File: a\n*** End Patch";
        assert_eq!(
            requested_change("apply_patch", &serde_json::json!({ "input": short })).as_deref(),
            Some(short)
        );
    }

    // Every path is a write target, resolved and normalized like the tool's;
    // `..` survives for canonical_location to refuse.
    #[test]
    fn file_targets_list_every_patch_path_as_a_write() {
        let root = Path::new("/workspace/root");
        let patch = "*** Begin Patch\n*** Add File: ./a//b.txt\n+x\n*** Delete File: /abs/c.txt\n*** Update File: src/old.rs\n*** Move to: ../moved.rs\n@@\n-a\n+b\n*** End Patch";
        let args = serde_json::json!({ "input": patch });
        assert_eq!(
            executor(Some(root)).file_targets("apply_patch", &args),
            Ok(vec![
                (root.join("a/b.txt"), true),
                (PathBuf::from("/abs/c.txt"), true),
                (root.join("src/old.rs"), true),
                (PathBuf::from("/workspace/root/../moved.rs"), true),
            ])
        );
        let resolved: Vec<_> = apply_patch::targets(
            "*** Begin Patch\n*** Add File: ./a//b.txt\n+x\n*** End Patch",
            Some(root),
        )
        .unwrap()
        .into_iter()
        .map(|target| (target.resolved, true))
        .collect();
        assert_eq!(
            executor(Some(root)).file_targets(
                "apply_patch",
                &serde_json::json!({
                    "input": "*** Begin Patch\n*** Add File: ./a//b.txt\n+x\n*** End Patch"
                })
            ),
            Ok(resolved)
        );
        // Without a workspace a relative path stays relative, which no
        // boundary places.
        assert_eq!(
            executor(None).file_targets("apply_patch", &args).unwrap()[0],
            (PathBuf::from("./a/b.txt"), true)
        );
        for input in ["not a patch", ""] {
            assert_eq!(
                executor(Some(root))
                    .file_targets("apply_patch", &serde_json::json!({ "input": input })),
                Ok(Vec::new())
            );
        }
    }
}

#[cfg(all(test, unix))]
mod allowed_identity_compatibility_tests {
    use sandbox::BoundaryRegion;

    fn region_access(regions: &[BoundaryRegion], path: &std::path::Path) -> Option<PathAccess> {
        ResolvedRegions::resolve(regions)
            .select(path)
            .and_then(|selection| selection.access())
    }

    use super::*;

    // Allowed directories remain live path grants: unlike thread RO roots, each
    // new resolution (one per call) follows a replaced allowed root.
    #[test]
    fn project_allowed_root_still_follows_a_replacement_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let allowed = temp.path().join("allowed");
        let other = temp.path().join("other");
        std::fs::create_dir(&allowed).unwrap();
        std::fs::create_dir(&other).unwrap();
        let regions = vec![BoundaryRegion {
            identity: None,
            fixed_root: false,
            path: allowed.clone(),
            access: Some(PathAccess::ReadWrite),
        }];
        let file = other.canonicalize().unwrap().join("secret");
        assert_eq!(region_access(&regions, &file), None);
        std::fs::rename(&allowed, temp.path().join("old")).unwrap();
        std::os::unix::fs::symlink(&other, &allowed).unwrap();
        assert_eq!(region_access(&regions, &file), Some(PathAccess::ReadWrite));
    }
}

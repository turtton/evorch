use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use browser::agent::{AgentError, PageAgent, PageProvider, UploadTarget};
use sandbox::pinned::{ResolvedRegions, TargetKind, TargetSelection};
use sandbox::upload::UploadBatch;
use sandbox::{BoundaryRegion, PathAccess};
use serde_json::{Value, json};

use crate::executor::ToolExecutionContext;
use crate::file_scope::{FileScope, open_selected};

const TOOL: &str = "browser_upload_file";
const MAX_UPLOAD_BYTES: u64 = 32 * 1024 * 1024;
const NO_BOUNDARY: &str =
    "browser_upload_file needs the run's sandbox boundary, and this run has none";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UploadRequest {
    pub(super) reference: String,
    pub(crate) paths: Vec<String>,
}

impl UploadRequest {
    pub(crate) fn parse(args: &Value) -> Result<Self, String> {
        let reference = args
            .get("ref")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or("missing ref")?
            .to_owned();
        let paths = args
            .get("paths")
            .and_then(Value::as_array)
            .filter(|paths| !paths.is_empty())
            .ok_or("missing paths")?
            .iter()
            .map(|path| {
                path.as_str()
                    .map(str::to_owned)
                    .ok_or("upload paths must be strings")
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { reference, paths })
    }
}

/// The one batch that was reviewed for this call, page, document and input.
pub struct BrowserUploadApproval {
    pub(super) page: Weak<PageAgent>,
    target: UploadTarget,
    run_id: String,
    call_id: String,
    request: UploadRequest,
    locations: Vec<PathBuf>,
    batch: Mutex<Option<UploadBatch>>,
}

impl std::fmt::Debug for BrowserUploadApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserUploadApproval")
            .finish_non_exhaustive()
    }
}

impl BrowserUploadApproval {
    pub(crate) fn locations(
        &self,
        run_id: &str,
        call_id: Option<&str>,
        request: &UploadRequest,
    ) -> Result<&[PathBuf], String> {
        if self.run_id != run_id
            || Some(self.call_id.as_str()) != call_id
            || self.request != *request
        {
            return Err("upload does not match the reviewed call".into());
        }
        Ok(&self.locations)
    }
}

pub(crate) fn upload_boundary_denial(location: &Path) -> String {
    format!(
        "{} is outside what this run's sandbox may read (the project root and this thread's $TMPDIR, plus read-only system, tool output and Cargo/rustup cache paths), so it cannot be uploaded",
        location.display()
    )
}

fn readable<'a>(scope: &'a FileScope, path: &Path) -> Result<&'a TargetSelection, AgentError> {
    scope
        .referent(TOOL, path)
        .map_err(|error| AgentError::Refused(error.to_string()))?
        .filter(|target| {
            matches!(
                target.access(),
                Some(PathAccess::ReadOnly | PathAccess::ReadWrite)
            )
        })
        .ok_or_else(|| AgentError::Refused(NO_BOUNDARY.into()))
}

fn staging_error(error: std::io::Error) -> AgentError {
    // tempfile errors can embed their path; never expose it in a tool result.
    AgentError::Refused(format!(
        "could not use private upload staging: {}",
        error.kind()
    ))
}

fn regions(scope: &FileScope) -> Result<Vec<BoundaryRegion>, AgentError> {
    scope
        .upload_regions()
        .ok_or_else(|| AgentError::Refused(NO_BOUNDARY.into()))
}

fn check_locations(regions: &[BoundaryRegion], locations: &[PathBuf]) -> Result<(), AgentError> {
    let current = ResolvedRegions::resolve(regions);
    for location in locations {
        if !current
            .select(location)
            .is_some_and(|selection| selection.access().is_some())
        {
            return Err(AgentError::Refused(upload_boundary_denial(location)));
        }
    }
    Ok(())
}

struct Prepared {
    batch: UploadBatch,
    locations: Vec<PathBuf>,
    lengths: Vec<usize>,
}

async fn prepare(request: &UploadRequest, scope: &FileScope) -> Result<Prepared, AgentError> {
    let targets = request
        .paths
        .iter()
        .map(|path| readable(scope, Path::new(path)))
        .collect::<Result<Vec<_>, _>>()?;
    let locations = targets
        .iter()
        // A selection exactly at a file bind's root may end in a separator
        // from joining its empty relative path. Report the canonical spelling.
        .map(|target| target.location().components().collect::<PathBuf>())
        .collect::<Vec<_>>();
    let initial = regions(scope)?;
    check_locations(&initial, &locations)?;
    let mut batch = scope.new_upload_batch(&initial).map_err(staging_error)?;
    let mut lengths = Vec::with_capacity(targets.len());
    for ((path, location), target) in request.paths.iter().zip(&locations).zip(targets) {
        let refuse = |reason: String| AgentError::Refused(format!("{path}: {reason}"));
        // Open on the calling task. No worker gets the input path to reopen.
        let opened = open_selected(target).map_err(|error| refuse(error.to_string()))?;
        if opened.kind() != TargetKind::File {
            return Err(refuse("not a regular file".into()));
        }
        if location.to_str().is_none() {
            return Err(refuse("the path is not UTF-8".into()));
        }
        let basename = location
            .file_name()
            .ok_or_else(|| refuse("not a regular file".into()))?
            .to_owned();
        let file = opened.into_file();
        let length = file
            .metadata()
            .map_err(|error| refuse(error.to_string()))?
            .len();
        if length > MAX_UPLOAD_BYTES {
            return Err(refuse(too_large(length)));
        }
        let (next, bytes) = tokio::task::spawn_blocking(move || {
            let content = checked_content(file)?;
            batch
                .write(&basename, &content)
                .map_err(|error| staging_error(error).to_string())?;
            Ok::<_, String>((batch, content.len()))
        })
        .await
        .map_err(|error| AgentError::Refused(format!("upload check failed: {error}")))?
        .map_err(refuse)?;
        batch = next;
        lengths.push(bytes);
    }
    Ok(Prepared {
        batch,
        locations,
        lengths,
    })
}

fn too_large(length: u64) -> String {
    format!("{length} bytes is over the {MAX_UPLOAD_BYTES}-byte upload limit")
}

fn checked_content(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut content = Vec::new();
    reader
        .take(MAX_UPLOAD_BYTES + 1)
        .read_to_end(&mut content)
        .map_err(|error| error.to_string())?;
    if content.len() as u64 > MAX_UPLOAD_BYTES {
        return Err(too_large(content.len() as u64));
    }
    if let Some(rule) =
        secret_guard::SecretRedactor::from_env().detect(&String::from_utf8_lossy(&content))
    {
        return Err(format!(
            "looks like it contains a credential ({rule}), so it is not uploaded"
        ));
    }
    Ok(content)
}

#[cfg(test)]
#[test]
fn upload_rejects_stream_larger_than_the_prechecked_length() {
    let error = checked_content(std::io::repeat(b'a')).unwrap_err();
    assert_eq!(error, too_large(MAX_UPLOAD_BYTES + 1));
}

pub(super) async fn send(
    page: &PageAgent,
    ctx: &ToolExecutionContext,
    request: UploadRequest,
) -> Result<(), AgentError> {
    let scope = &ctx.file_scope;
    let approval = ctx.browser_upload_approval.as_deref();
    let (batch, locations) = if let Some(approval) = approval {
        let locations = approval
            .locations(&ctx.run_id, ctx.call_id.as_deref(), &request)
            .map_err(AgentError::Refused)?;
        for (path, location) in request.paths.iter().zip(locations) {
            if readable(scope, Path::new(path))?.location() != *location {
                return Err(AgentError::Refused(upload_boundary_denial(location)));
            }
        }
        let batch = approval
            .batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| AgentError::Refused("upload approval was already used".into()))?;
        (batch, locations.to_vec())
    } else {
        let prepared = prepare(&request, scope).await?;
        (prepared.batch, prepared.locations)
    };
    page.upload_staged_files_to(
        &request.reference,
        batch,
        approval.map(|a| &a.target),
        |batch| {
            let current = regions(scope)?;
            check_locations(&current, &locations)?;
            batch.check_regions(&current).map_err(|error| {
                // This check only resolves regions, not any paths within the batch.
                AgentError::Refused(format!("could not use private upload staging: {error}"))
            })
        },
    )
    .await
}

pub(crate) async fn upload_review(
    provider: &dyn PageProvider,
    run_id: &str,
    call_id: &str,
    request: UploadRequest,
    root: Option<&Path>,
    scope: &FileScope,
) -> Result<(Value, BrowserUploadApproval), String> {
    let page = provider
        .open_page(run_id)
        .await
        .ok_or("no browser page is open for this run; take a browser_snapshot first")?;
    let target = page
        .upload_target(&request.reference)
        .await
        .map_err(|error| error.to_string())?;
    let origin = url::Url::parse(&target.frame_origin)
        .map_err(|_| "could not identify the upload input's security origin")?
        .origin();
    if !matches!(origin, url::Origin::Tuple(..)) {
        return Err("could not identify the upload input's security origin".into());
    }
    let Prepared {
        batch,
        locations,
        lengths,
    } = prepare(&request, scope)
        .await
        .map_err(|error| error.to_string())?;
    let files = locations
        .iter()
        .zip(lengths)
        .map(|(path, bytes)| {
            let shown = root
                .and_then(|root| path.strip_prefix(root).ok())
                .unwrap_or(path);
            json!({"path": shown, "bytes": bytes})
        })
        .collect::<Vec<_>>();
    Ok((
        json!({
            "form_origin": origin.ascii_serialization(),
            "form_url": target.frame_url,
            "page_url": target.page_url,
            "files": files,
        }),
        BrowserUploadApproval {
            page: Arc::downgrade(&page),
            target,
            run_id: run_id.into(),
            call_id: call_id.into(),
            request,
            locations,
            batch: Mutex::new(Some(batch)),
        },
    ))
}
